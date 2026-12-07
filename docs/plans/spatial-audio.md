# Spatial Audio Plan

**Status:** Implemented 2026-12-06. Phase 6 shipped without the first-person example, which is no longer in the repository; see ADR-0007's implementation notes.

Implements **ADR-0007 (Spatial Audio)** on top of **ADR-0006 (Audio Backends)**.
Estimated size: 300–400 lines including tests, mostly in the two backends.

## Goal

Sounds can come from a position in the world: they get quieter with distance and pan left/right relative to the listener. Native and web sound the same. Existing 2D sounds and APIs stay unchanged.

## Non-goals

- Doppler. Web Audio removed it from the spec.
- Sound cones and directional emitters.
- Occlusion and reverb zones.
- HRTF on native. The web gets it as an opt-in.
- Attaching sounds to scene nodes or `PickId`s. Emitters are moved with explicit commands.

## Consumer API

```rust
use flow_ngin::audio::{AudioCmd, Emitter, Listener, PlaySettings, SoundId};

const FIRE: SoundId = SoundId(10);

// start a looping sound at a world position
Out::Audio(AudioCmd::Play {
    path: "campfire.ogg".into(),
    id: Some(FIRE),
    settings: PlaySettings {
        looped: true,
        spatial: Some(Emitter::at((4.0, 0.0, -2.0))),
        ..Default::default()
    },
})

// move it, e.g. every frame from on_update for moving sources
Out::Audio(AudioCmd::SetPosition { id: FIRE, position: (5.0, 0.0, -2.0).into() })

// the listener follows the camera by default; override for third-person games
Out::Audio(AudioCmd::SetListener(Listener::Fixed {
    position: player_pos,
    forward: player_dir,
    up: Vector3::unit_y(),
}))
Out::Audio(AudioCmd::SetListener(Listener::Camera)) // back to the default
```

### New types (`src/audio/spatial.rs`, re-exported from `audio`)

```rust
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Emitter {
    pub position: Point3<f32>,
    pub distance_model: DistanceModel, // default Inverse
    pub ref_distance: f32,             // default 1.0      (Web Audio default)
    pub max_distance: f32,             // default 10_000.0 (Web Audio default)
    pub rolloff: f32,                  // default 1.0      (Web Audio default)
    pub panning: PanningModel,         // default EqualPower
}
impl Emitter { pub fn at(position: impl Into<Point3<f32>>) -> Self }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DistanceModel { Linear, #[default] Inverse, Exponential }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PanningModel { #[default] EqualPower, /// web only; native uses EqualPower
                        Hrtf }

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum Listener {
    #[default] Camera,
    Fixed { position: Point3<f32>, forward: Vector3<f32>, up: Vector3<f32> },
}
```

### Changes to existing types (`src/audio/mod.rs`)

- `PlaySettings` gets `spatial: Option<Emitter>`, defaulting to `None`. It stays `Copy`.
- `AudioCmd` gets `SetPosition { id: SoundId, position: Point3<f32> }` and `SetListener(Listener)`.

## Reference math (Web Audio spec, so both platforms match)

Below, `d` is the distance, `ref` is `ref_distance`, `max` is `max_distance` and `f` is `rolloff`.

**Distance gain:**
- `Linear`: `1 - f * (clamp(d, ref, max) - ref) / (max - ref)`. Here `f` is clamped to `[0, 1]`. If `ref == max`, the gain is `1 - f`.
- `Inverse`: `ref / (ref + f * (max(d, ref) - ref))`
- `Exponential`: `(max(d, ref) / ref).powf(-f)`

**Azimuth** of the source relative to the listener, in degrees:
```
v = source - listener;           if v ≈ 0 → azimuth = 0
v = normalize(v)
right = normalize(forward × up); fwd = normalize(forward); up' = right × fwd
p = normalize(v - dot(v, up') * up');   if p ≈ 0 → azimuth = 0
az = acos(dot(p, right)).to_degrees()
if dot(p, fwd) < 0 { az = 360 - az }
az = if az <= 270 { 90 - az } else { 450 - az }
```

**Equal-power pan for mono input:**
```
fold behind to front: if az < -90 { az = -180 - az } else if az > 90 { az = 180 - az }
x = (az + 90) / 180
left = cos(x * π/2), right = sin(x * π/2)
```

The final per-channel gains are `distance_gain * left` and `distance_gain * right`. Volume, fades and master volume still multiply on top, as today.

**Input:** spatial voices average stereo to mono first (`0.5 * (L + R)`). On the web this is enforced with `PannerNode.channelCount = 1` and `channelCountMode = "explicit"`, which uses the same speaker downmix rule.

## Implementation phases

### Phase 1: Shared types and math (no backend changes)

- Add `src/audio/spatial.rs` with the types above.
- Add three pure functions there:
  - `distance_gain(&Emitter, d) -> f32`
  - `azimuth(listener: &ListenerPose, source) -> f32`
  - `equal_power(az) -> (f32, f32)`
  - `ListenerPose { position, forward, up }` is the resolved pose. `Listener::Camera` resolves to the camera's pose.
- Guard degenerate input:
  - A zero vector or `forward ∥ up` gives azimuth 0 (centred).
  - NaN positions are ignored.
  - `max < ref` is clamped to `max = ref`.
- Unit tests:
  - Each distance model at `d < ref`, `d = ref`, between, and `d > max`, against the formulas above.
  - Pan law: centred gives `(cos 45°, sin 45°)`, hard right gives `(0, 1)`, hard left gives `(1, 0)`, and directly behind folds to centred.
  - Azimuth for the four cardinal directions with the default listener (forward `-Z`, up `+Y`).

### Phase 2: Commands and bookkeeping (`src/audio/mod.rs`)

- Re-export the new types and extend `PlaySettings` and `AudioCmd`.
- `Audio` gains `listener: Listener` and `pose: ListenerPose`, the resolved pose.
- `apply()`:
  - `SetPosition`:
    - For a `Pending` slot, update `settings.spatial.position`, the same way volume is recorded today.
    - For a `Playing` slot, call `output.set_emitter(voice, position, &pose)`.
    - Ignore sounds that aren't spatial.
  - `SetListener(l)`: store `l`. For `Fixed`, resolve the pose and call `voices.update_listener(&pose)`.
- New crate-private method `Audio::follow_camera(&mut self, pose: ListenerPose)`. It's a no-op unless `listener == Camera` and the pose actually changed (compare with an epsilon).
- `Voices::update_listener(&pose)` walks the `Playing` slots and calls `output.set_listener(&pose)` once, then `output.respatialize(voice, &pose)` for each spatial voice. The second call is a no-op on the web.
- When a sound starts (`start`, `start_waiting`), the current pose is passed to `output.play(..)` so a spatial voice starts with the right gains.
- Tests (native, detached mixer):
  - A spatial `PlaySound` at hard right puts its output on the right channel only. The detached test mixer becomes 2-channel for these tests.
  - `SetPosition` while pending is applied when the sound starts.
  - `SetListener(Fixed)` changes the gains of running voices.
  - `follow_camera` is ignored while the listener is `Fixed`.
  - `SetPosition` on a 2D sound or an unknown id does nothing.

### Phase 3: Native backend (`src/audio/native.rs`)

- `VoiceCtl` gets `gain_left: AtomicF32` and `gain_right: AtomicF32`, initialised by `reset()`.
- The native `Voice` gets `emitter: Option<Emitter>` (game thread) to recompute gains when the listener moves.
- `Output::play(slot, sound, settings, &pose)`:
  - If `settings.spatial` is set, compute the gains from `spatial.rs` and store them.
  - Build the `VoiceSource` in spatial mode.
- `Output::set_emitter` and `Output::respatialize` recompute the gains and store them in the atomics.
- `VoiceSource` spatial mode:
  - Report `channels() == 2`.
  - Per input frame: average the channels to mono, then emit `mono * gl` and `mono * gr`, keeping the pending right sample in a field.
  - Smooth `gl`/`gr` toward the atomics' targets with a short linear ramp, about 10 ms of samples. Reuse the existing ramp pattern so movement doesn't crackle.
  - Volume, fades, pause, stop and master volume are applied as today.
- Tests:
  - A mono input in spatial mode gives interleaved L/R with the expected gains.
  - A stereo input is averaged.
  - A gain change ramps instead of jumping.
  - A 2D voice is unchanged (existing tests still pass).

### Phase 4: Web backend (`src/audio/web.rs`, `Cargo.toml`)

- Add web-sys features to `audio`: `PannerNode`, `DistanceModelType`, `PanningModelType`, `AudioListener`, `ChannelCountMode`.
- `Voice` gets `panner: Option<PannerNode>`. For a spatial voice the graph is `source → gain → panner → master`. `release`/`stop` disconnect the panner too.
- When playing:
  - Create the panner.
  - `set_channel_count(1)` and `set_channel_count_mode(Explicit)`.
  - Set the distance model, `ref_distance`, `max_distance` and `rolloff_factor`.
  - Set the panning model (`equalpower`, or `HRTF` when requested).
  - Set the initial `position_x/y/z`.
- `set_emitter`: `position_*().set_target_at_time(v, now, 0.01)` for smooth movement.
- `set_listener`: `context.listener().set_position(..)` and `set_orientation(forward.., up..)`. web-sys has no smoothing here.
- `respatialize`: no-op, because the browser recomputes on its own.
- Manual test only (no wasm test harness in the repo). See Verification.

### Phase 5: Engine integration (`src/camera.rs`, `src/flow.rs`)

- `Camera::forward() -> Vector3<f32>` uses the same expression as `calc_matrix`. `Camera::up() -> Vector3<f32>` is `normalize(right × forward)` with `right = normalize(forward × unit_y)`. Yaw and pitch stay private.
- In `RedrawRequested`, right after the camera update (the `update_view_proj` call), call `state.ctx.audio.follow_camera(ListenerPose { position, forward, up })`. This sits behind `#[cfg(feature = "audio")]`.

### Phase 6: Example and docs

- `examples/first-person`:
  - Generate a looping `campfire.wav` (crackle) in `build.rs`, like `swing.wav`/`music.wav`.
  - Play it from `Scene::on_init` with `spatial: Some(Emitter::at(..))` on a terrain column near the start.
  - Walking around it should pan and attenuate it.
- `README.md`: add a short spatial example to the Audio section and tick `- [x] Spatial audio`.
- ADR-0007: change the status to **Accepted** and fill in anything that changed during implementation. Add a pointer to it in ADR-0006's Consequences ("Spatial audio … see ADR-0007").

## Files touched

| File | Change |
|---|---|
| `src/audio/spatial.rs` (new) | Types, math, unit tests |
| `src/audio/mod.rs` | Re-exports, `PlaySettings.spatial`, `SetPosition`/`SetListener`, listener state, `follow_camera` |
| `src/audio/native.rs` | Gain atomics, spatial `VoiceSource` mode, `set_emitter`/`respatialize` |
| `src/audio/web.rs` | Optional `PannerNode` per voice, listener updates |
| `Cargo.toml` | Five web-sys features in `audio` |
| `src/camera.rs` | `Camera::forward()`, `Camera::up()` |
| `src/flow.rs` | Listener follows the camera after the per-frame camera update |
| `examples/first-person/*` | Spatial campfire emitter |
| `README.md`, `docs/adr/0006-*.md`, `docs/adr/0007-*.md` | Docs |

## Verification

- `cargo test --features audio --lib`: the math, bookkeeping and native voice tests from phases 1–3.
- `cargo check` with and without `audio`, for native and `--target wasm32-unknown-unknown`. `cargo clippy` should show no new warnings in `src/audio`.
- Native manual test: `cargo run` in `examples/first-person`. The campfire is louder close up, quieter far away, moves from ear to ear when turning, and is centred when facing it or facing directly away.
- Web manual test: `wasm-pack build --target web` in `examples/first-person`, then serve `index.html`. It should behave the same after the first click. Compare by ear with native at the same spots.
- Linux native builds need the ALSA headers and `pkg-config` (see README).

## Risks and open questions

- **Clipping:** several close spatial sounds add up past ±1.0. There's no limiter yet (ADR-0006). Consider a master limiter in the same release.
- **Web listener jumps:** `AudioListener` changes aren't smoothed. If there are audible clicks on fast camera turns, check whether a newer web-sys exposes `AudioListener.positionX/forwardX` AudioParams and switch to `set_target_at_time`.
- **Up vector when looking straight up or down:** `Camera::up()` degenerates when the camera looks exactly along ±Y. Controllers clamp pitch below ±90°, but `spatial.rs` should still fall back to centred panning there.
- **Moving emitters cost `Out::Composed` allocations** when combined with other outputs. If that shows up in profiles, consider letting sounds follow a scene node or `PickId` (separate feature).
