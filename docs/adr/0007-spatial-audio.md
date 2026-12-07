# ADR-0007: Spatial Audio

**Status:** Accepted (implemented 2026-12-06)
**Date:** 2026-12-01

## Cross-references

- **ADR-0006 (Audio Backends)** is the base for this ADR: command-based `Out::Audio`, caller-chosen `SoundId`s, the voice slot table, rodio on native and Web Audio nodes on the web.
- **Spatial Audio Plan** (`docs/plans/spatial-audio.md`) implements this decision step by step.

## Context

Sounds are currently 2D. Every voice is scaled by its own volume and the master volume and then summed (see ADR-0006). Games need sounds that come from a position in the world: quieter with distance, and panned left or right relative to where the player looks.

Constraints from the existing design:

- **One consumer API on both platforms:** native (rodio) and web (Web Audio) must sound the same for the same commands.
- **What's available:**
  - The engine updates the camera every frame in its `RedrawRequested` handler, which has `&mut Context`.
  - The engine uses a right-handed, y-up coordinate system (`Matrix4::look_to_rh` with `Vector3::unit_y()`). Web Audio uses the same convention: listener forward `(0, 0, -1)`, up `(0, 1, 0)`.
  - web-sys 0.3.106 provides:
    - `PannerNode`, with `position_x/y/z` AudioParams, distance model, rolloff and panning model.
    - `AudioListener`, with only the older `set_position`/`set_orientation` methods. All browsers support them, including Safari.
  - rodio 0.23 has `source::Spatial` and `SpatialPlayer`.

## Options Considered

### Native panning and attenuation

#### Option A: rodio's `Spatial` / `SpatialPlayer`

- Fixed: two ear points, inverse-square distance, gain capped at 1.0. Rolloff, reference distance and max distance can't be configured.
- It sounds different from Web Audio's `PannerNode`, which breaks platform parity.

#### Option B: Own gain computation on native that mirrors `PannerNode`, with `PannerNode` on the web

- **Native:** the game thread computes left/right gains with Web Audio's own formulas. It writes the gains into two new atomics in the voice's existing `VoiceCtl`. `VoiceSource` smoothly ramps toward them per sample.
- **Web:** `source → GainNode → PannerNode → master`, with the panner set to the same parameters.
- **Parity:** the web panner runs with `channelCount = 1` and `channelCountMode = "explicit"`, so stereo files are averaged to mono before panning, exactly like native.
- **HRTF:** available on the web for free as an opt-in.

#### Option C: Gains computed in Rust for both platforms (web uses `GainNode` + `StereoPannerNode`)

- One implementation of the math gives bit-for-bit parity.
- It loses HRTF on the web.
- It moves the per-frame work on the web from the browser's audio thread to the game thread.
- Smoothing on the web would have to be scheduled by hand.

#### Option D: HRTF on native (e.g. the `hrtf` crate)

- It needs an extra dependency plus impulse-response data, and convolution costs CPU per voice. Too much for a first version.

### Listener

- **Explicit only:** every game has to send the listener pose every frame.
- **Follow the camera by default, with an explicit override:** zero effort for first-person and free cameras. Third-person games set a fixed listener, e.g. at the player.

### Moving emitters

- **Explicit `SetPosition { id, position }` commands** sent from `on_update`:
  - Simple and allocation-free per command.
  - A hook that already returns other outputs needs `Out::Composed`, which allocates a `Vec`.
- **Attaching sounds to a `PickId` / scene node** so the engine moves them automatically:
  - More convenient.
  - It needs a link from audio slots to scene objects, which is a separate feature.

## Decision

- **Backends:** Option B. Native mirrors Web Audio's `PannerNode` math (equal-power panning, Web Audio distance models and defaults). The web uses `PannerNode` with input forced to mono. HRTF is web-only and opt-in.
- **Listener:** follows the camera by default (`Listener::Camera`). `AudioCmd::SetListener(Listener::Fixed { .. })` overrides it, and `SetListener(Listener::Camera)` switches back.
- **Moving emitters:** explicit `AudioCmd::SetPosition` commands. Attaching sounds to scene nodes is left for later.
- **API:** additive. `PlaySettings` gets `spatial: Option<Emitter>`, where `None` keeps today's 2D behaviour. `AudioCmd` gets `SetPosition` and `SetListener`.
- **Out of scope:** Doppler (removed from the Web Audio spec), sound cones and directional emitters, occlusion, and reverb zones.

## Consequences

- **Nothing existing changes:** the slot table, command enum, per-voice controls and per-voice gain node stay. 2D sounds keep their current code path.
- **Additions:**
  - Native: two atomics per voice slot and a stereo output mode in `VoiceSource`.
  - Web: one optional `PannerNode` per voice.
  - Engine: `Camera::forward()`/`up()` accessors, since yaw and pitch are private.
- **Platform differences:**
  - Parity holds for equal-power panning with the same distance model, as long as stereo files are averaged to mono on both sides.
  - HRTF is the one deliberate difference: web-only, documented.
  - The web listener moves without smoothing, because web-sys only exposes `set_position`/`set_orientation`. Emitters are smoothed on both platforms. If web-sys adds the `AudioListener.positionX` AudioParams, the listener can be smoothed too.
- **Cost:**
  - Native recomputes gains for at most `MAX_VOICES` voices, and only when the listener or an emitter moves.
  - The web makes about 6 JS calls per frame for the listener.
- **Possible follow-ups:**
  - Attaching emitters to scene nodes.
  - Cones (`PannerNode` supports them; native needs an orientation term).
  - A limiter on the master bus. Many spatial sounds near the listener increase the risk of clipping (see ADR-0006).

## Implementation notes

- **Math:** the shared math is in `src/audio/spatial.rs`. `Emitter::normalized()` clamps the parameters (positive reference distance, `max ≥ ref`, non-negative rolloff), and both backends use the clamped values. Native computes gains with `gains()`; the web panner is given the same numbers.
- **Native voices:** spatial voices report two channels. Their left/right gains are two atomics in `VoiceCtl` that `VoiceSource` ramps to over 10 ms. When paused, a voice still outputs the right sample of a frame it has started, so the channels stay aligned.
- **Web movement:** emitters move with `set_target_at_time` (10 ms time constant). The listener is updated with `AudioListener::set_position`/`set_orientation`, without smoothing.
- **Listener updates:** the engine calls `Audio::follow_camera` right after the per-frame camera update. It does nothing while the listener is `Fixed` or the camera hasn't moved. `ctx.audio.listener()` reports the current mode.
- **Example skipped:** the plan's example phase (a campfire in `examples/first-person`) was skipped, because that example is no longer in the repository. Unit tests cover the math, the native voices and the command bookkeeping.

