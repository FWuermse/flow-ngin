# Flow NGIN

A simple cross-plattform instancing-oriented game engine with focus on full WASM-compatibility.

You may want to use this engine if:
- You heavily rely on instancing (many instances of the same model)
- You need full browser compatibility
- You like to use Rust exclusively for all platforms
- You don't need a GUI for game development
- You prefer code over low-code

## Examples

- [Hitbox Playground](https://hitbox.fortressflow.com): Visualization of multiple hitbox strategies
- [Fortressflow Builder](https://builder.fortressflow.com) (requires Google sign-in)
- [Fortressflow Demo](https://play.fortressflow.com) (requires Google sign-in)

## Features

- [x] Model loading:
  - [x] Loading OBJ files
    - [x] Meshes
    - [x] Normals
    - [x] Tex-coords
  - [x] Loading GLTF files
    - [x] Meshes
    - [x] Normals
    - [x] Tex-coords
    - [x] Tangents
    - [x] Bitangents
    - [x] Textures
    - [x] Normal Maps
    - [x] Multiple Animation Tracks
    - [ ] Rigs (Not planned at the moment)
- [x] Light
- [x] Animations
  - [x] Hierarchies
  - [x] Position Interpolation
  - [x] Time-based
- [x] Camera
- [x] Audio (feature `audio`)
  - [x] wav, ogg, mp3, flac
  - [x] Volume, fades, looping, pause
  - [x] Spatial audio
- [x] Shading
  - [x] Blinn-Phong
  - [x] Normal Map support
- [ ] Shadows
- [x] Picking 
- [x] Ray casting
- [ ] Terrain generation
  - [x] Multi-texture Terrain
  - [ ] Deterministic Terrain generation
  - [ ] Seed as input parameter
- [x] User Interface
  - [x] Button
  - [x] Icons (including transparency)
  - [x] Responsiveness

## Sun shadows

Standard materials use one directional sun even when shadows are disabled.
Set the light in any flow's `on_init`. Colours are linear RGB. Ambient light
remains visible when direct intensity is zero or an object is in shadow.

```rust
use flow_ngin::{shadow::ShadowConfig, sun::Sun};

ctx.sun = Sun {
    direction: [-0.55, 0.68, 0.47], // World-space direction towards the sun
    color: [1.0, 0.98, 0.9],
    intensity: 1.0,
    ambient_color: [0.62, 0.69, 0.79],
    ambient_strength: 0.1,
};

// Optional. One map serves the whole scene.
ctx.configure_shadows(ShadowConfig {
    resolution: 2048,
    distance: 512.0, // Full width of the camera-following square in world units
    ..Default::default()
});
```

| Render type | Casts | Receives |
|---|---|---|
| `Default`, `Defaults` | Yes, with the same 0.5 texture alpha cutoff | Yes |
| `Terrain` | Yes | Yes |
| `Transparent`, `Transparents` | Only with `transparent_casters: true` | Yes |
| `GUI` | No | No |

This also applies inside `Render::Composed`. Transparent casting skips zero opacity and
uses a solid cutout shadow for the remaining instances. Only submitted instances can
cast. If you cull objects in your flow, keep offscreen objects whose shadows reach the camera view.

`ctx.disable_shadows()` releases the shadow map and leaves every sun setting unchanged.

**Migrating an existing flow** — Replace writes to `ctx.light.uniform` with changes
to `ctx.sun`. The direction points towards the sun in world space. A position
relative to the world origin only gives the same direction at the origin.
Replace `light_update` with a change in `on_update` using `Out::Configure`.

```rust
Out::Configure(Box::new(move |ctx| {
    ctx.sun.direction = direction;
    ctx.sun.intensity = daylight;
}))
```

The built-in rotating point light and its mesh pipeline have been removed.
For custom draws using the standard material pipelines, pass `ctx.sun_bind_group()`
as group 2. A custom shader that declared the old light uniform needs the new
[shared WGSL bindings](src/pipelines/sun.wgsl).

The engine collects draws once and renders one depth map after `FrameStage::BeforeScene`.
Custom pipelines can add depth draws in `GraphicsFlow::on_shadow_render` using the
supplied projection and `shadow::FORMAT` at one sample. The first `shadow_projection`
override sets the projection for the frame. Use `after_shadows` for compute work
that needs the finished map. The map is available via `ctx.shadow_map()`.

## Audio

Enable the `audio` feature. Like every other side effect, sounds are requested by returning an `Out` from a flow hook.
Files are loaded from `assets/` and cached on first use:

```rust
use flow_ngin::audio::{AudioCmd, PlaySettings, SoundId};

const MUSIC: SoundId = SoundId(1); // ids are chosen by you, like `PickId`

Out::play("sfx/jump.ogg") // fire-and-forget

Out::Audio(AudioCmd::Play {
    path: "music.ogg".into(),
    id: Some(MUSIC),
    settings: PlaySettings { volume: 0.5, looped: true, fade_in: Some(Duration::from_secs(2)), ..Default::default() },
})
Out::Audio(AudioCmd::FadeOut { id: MUSIC, duration: Duration::from_secs(1) }) // also Stop, Pause, Resume, FadeTo, …

ctx.audio.is_finished(MUSIC) // queries work from every hook
```

Starting a sound with an id that is still playing replaces it.

Spatial sounds get an `Emitter`: they get quieter with distance and pan relative to the listener, which follows the camera by default:

```rust
use flow_ngin::audio::{Emitter, Listener};

const FIRE: SoundId = SoundId(10);

Out::Audio(AudioCmd::Play {
    path: "campfire.ogg".into(),
    id: Some(FIRE),
    settings: PlaySettings { looped: true, spatial: Some(Emitter::at((4.0, 0.0, -2.0))), ..Default::default() },
})
Out::Audio(AudioCmd::SetPosition { id: FIRE, position: (5.0, 0.0, -2.0).into() }) // e.g. every frame for moving sources
Out::Audio(AudioCmd::SetListener(Listener::Fixed { position, forward, up }))       // e.g. at a third-person player
```

Native and web use the same distance models (`Inverse` by default, `Linear`, `Exponential`) and equal-power panning.
`PanningModel::Hrtf` is available on the web only.

To load sounds up front (behind the loading screen), request them like any other asset with `Out::Load`/`Out::LoadBatch`.
`on_load` receives an `AssetSource::Sound`, and later `Play` commands with that path start instantly.

- **Web:** browsers keep audio muted until the first user gesture, so sounds start with the first click, key press or touch.
  Safari only added ogg/vorbis support recently, so use mp3 or wav if older Safari versions matter.
- **Linux:** building natively needs the ALSA headers and `pkg-config` (`apt install libasound2-dev pkg-config` or `dnf install alsa-lib-devel pkgconf`).
- Without an audio device (e.g. CI) every command does nothing; check with `ctx.audio.is_available()`.
- At most `audio::MAX_VOICES` (128) sounds play at once; further sounds are dropped with a warning.

## Tests and Verification

This engine currently has integration tests for an entire graphics module, unit tests for core functions,
and kani proofs for pure functions that rely on transformation calculations and similar.

### Running Unit Tests

```sh
cargo test
```

### Verify Kani Proofs

#### Setup

```sh
cargo install --locked kani-verifier
cargo kani setup
```

#### Execute tests

```sh
cargo kani
```

### Running Integration Tests

Note: integrations tests with golden-image-tests can currently only be executed on Wayland and Windows.

```sh
cargo test --features integration-tests,ui
```

## Supported Backends

+ Vulkan
+ Metal
+ DX12
+ WebGL (incl. WASM)
+ WebGPU (incl. WASM)
