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
- [x] Shadows
- [x] Picking 
- [x] Ray casting
- [ ] Terrain generation
  - [ ] Multi-texture Terrain
  - [ ] Deterministic Terrain generation
  - [ ] Seed as input parameter
- [x] User Interface
  - [x] Button
  - [x] Icons (including transparency)
  - [x] Responsiveness

## Optional engine features

Enable the features you need on your `flow-ngin` dependency. Cargo combines
the features requested by all dependencies in the same build.

| Feature | What it adds |
| --- | --- |
| `ui` | Widgets, `Render::GUI`, the GUI and flat picking pipelines, and `Context::screen_size`. Enable this even when submitting flat GUI draws directly. Custom draws, clipping, 3D picking and the loading screen work independently. |
| `validate-draws` | Skips and logs draws that exceed instance buffer capacity. Empty buffers and counts outside the GPU's range are always skipped. This feature leaves wgpu's own validation settings alone. |
| `profiling` | The F3 overlay, timing probes and GPU work ownership. The overlay works without `ui`. |
| `audio` | Audio decoding, playback and listener updates. |
| `asset-bundles` | Loading models from in-memory bundles. |
| `integration-tests` | Offscreen test frames and pixel readback. Add `ui` to run the widget tests. |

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
