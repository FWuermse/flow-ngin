# ADR-0006: Audio Backends

**Status:** Accepted
**Date:** 2026-11-30

## Context

Games need to play sound files, on native and in the browser, with volume, looping, fades and overlapping sounds.

The options considered were:

- **rodio everywhere:** one code path, but on wasm cpal feeds audio from the main thread, so slow frames can cause crackling. It also ships a software decoder in the wasm binary.
- **A custom mixer on cpal, run in an AudioWorklet on the web:** one DSP path on both platforms, as in [Processing Web Audio with Rust and WASM](https://whoisryosuke.com/blog/2025/processing-web-audio-with-rust-and-wasm/). This needs a second wasm module for the worklet, because the worklet scope cannot load the main wasm-bindgen module (no `URL`/`TextDecoder`). It also means writing decoding, resampling and mixing ourselves.
- **rodio on native, browser Web Audio nodes on the web.**

## Decision

The third option, behind the opt-in `audio` feature (`src/audio/mod.rs`):

- **Commands, not mutation through `&Context`:** runtime hooks only get `&Context`, so sounds are requested like every other side effect.
  A hook returns `Out::Audio(AudioCmd)` (or `Out::play(path)`), and `handle_flow_output` applies it to `ctx.audio` with `&mut Context`.
  `ctx.audio` itself only answers queries (`is_finished`, `is_available`, …). There is no interior mutability (`Cell`/`RefCell`) and no reference-counted bookkeeping.
- **Caller-chosen ids:** a hook cannot receive a return value from an `Out`, so sounds that need controlling get a `SoundId` picked by the caller, as with `PickId` in `Out::Load`.
  Starting a sound with an id that is still in use replaces the old sound.
  `Audio` keeps every sound in a table of at most `MAX_VOICES` (128) slots, the same fixed voice capacity game audio engines such as kira use.
- **Events can trigger sounds:** to let custom events (e.g. from `ui::Button` callbacks) play sounds directly, `on_custom_events` returns `Out<S, E>` instead of `Option<E>`.
  `Out::Forward(e)`, at the top level or inside `Composed`, passes the event to the next flow, and any other output consumes it.
  Returned from other hooks, `Out::Forward(e)` is discarded.
- **Loading:** a `Play` for an uncached path reserves a slot and makes `apply` return the path.
  The engine loads it with `load_binary` (so paths resolve like other assets) and delivers it through `FlowEvent::SoundLoaded`.
  Commands for a sound whose file is still loading are recorded in its slot and applied once it starts.
  Sound files requested through `Out::Load` decode to `AssetSource::Sound` and are added to the same cache.
  Decoding uses the `Decoder` handed to loaders in `InitContext::audio`. On the web that is the output's `AudioContext`, so decoding needs no global or lazily created context.
- **Native (`src/audio/native.rs`):** rodio's device sink, mixer and decoder only.
  Volume, fades, looping, pause and stop are applied by our own `VoiceSource`.
  Only two kinds of state are shared with the audio thread.
  The decoded samples are shared because the cache and every voice playing a sound read them.
  The `Controls` are shared too: one allocation holding the master volume and an atomic control block per voice slot.
  This keeps our exposure to rodio's frequently changing API (sinks/players, stream builders) small.
- **Web (`src/audio/web.rs`):** `decodeAudioData` for decoding. Each voice is `AudioBufferSourceNode → GainNode → master GainNode → destination`.
  Mixing and gain ramps run on the browser's audio thread. Pausing records the position and recreates the single-use source node on resume.
  Whether a voice has finished is computed from the context clock (`ends_at`), so no `onended` callbacks are needed.
- **Autoplay:** the `AudioContext` starts suspended. Capture-phase `pointerdown`/`mousedown`/`keydown`/`touchend` listeners on `window` resume it.
  This does not depend on whether winit's event dispatch still counts as inside the user gesture.
- **No device:** `Audio` logs one warning and every command becomes a no-op, so headless tests keep working.

## Consequences

- The consumer API is identical on both platforms, and sound files work with the existing loading screen.
- Breaking: every `on_custom_events` implementation changes from `None`/`Some(e)` to `Out::Empty`/`Out::Forward(e)`.
- Sounds cannot be started from `on_render` (it returns no `Out`).
- Two backends must be kept behaviourally in sync. Unit tests cover only the native side and the shared cache/handle logic.
- Speed is fixed per sound on native, because `VoiceSource` reports it as a sample-rate change.
- Custom DSP is out of scope. If it is needed, an AudioWorklet node (web) and a `Source` adapter (native) can be inserted before the master gain without changing the public API.
- Spatial audio is not implemented yet. `PannerNode` (web) and a channel-panning `Source` (native) would fit into the same structure.
