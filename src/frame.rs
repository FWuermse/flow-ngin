//! A flow's own GPU work in the frame, and what it can read there.
//!
//! The engine records every frame on one command encoder. The **scene** (light model, opaque
//! and terrain draws, `Render::CustomOpaque`, then transparent objects, the GUI and
//! `Render::Custom`) in its main render pass. A flow that needs more (compute work such as
//! culling, passes that read the depth buffer, effects that read the last frame) returns
//! [`GpuWork`] from `GraphicsFlow::on_gpu_work` for one of three [`FrameStage`]s:
//!
//! - [`FrameStage::BeforeScene`]: before the main pass. The depth buffer still holds the last
//!   frame's depth.
//! - [`FrameStage::AfterOpaque`]: after the opaque phase (opaque, terrain and opaque custom
//!   draws), before transparent objects and the GUI. The engine ends the main pass here and
//!   continues it afterwards, but only in frames where some flow has work at this stage.
//! - [`FrameStage::AfterScene`]: after the whole scene, before it is shown.
//!
//! Each work item records its own render or compute passes on the frame's encoder, with the
//! frame's [`FrameTargets`]: the readable depth buffer, the colour attachments to draw on, the
//! camera matrices of this and the last frame, and (when enabled with
//! `Context::enable_scene_targets`) this frame's and the last frame's colour as textures.
//!
//! Optional device features (e.g. timestamp queries, indirect first instance) are requested
//! with `flow::run_with` and a [`RunConfig`]; `Context::features` tells which ones the device
//! got.

use anyhow::bail;
use cgmath::{Matrix4, SquareMatrix};

use crate::{context::Context, data_structures::texture::Texture};

/// How the device is created (`flow::run_with`).
#[derive(Clone, Debug, Default)]
pub struct RunConfig {
    /// Features the app can't run without: starting fails if the adapter lacks one.
    pub required_features: wgpu::Features,
    /// Features the app uses when the adapter has them; `Context::features` tells which ones.
    pub optional_features: wgpu::Features,
    /// Limits to ask for instead of the engine's defaults (the WebGL2 limits on GL, wgpu's
    /// defaults elsewhere), within what the adapter supports.
    pub required_limits: Option<wgpu::Limits>,
    /// Opt in to experimental mesh pipelines where the adapter supports them.
    /// wgpu 30 compiles WGSL mesh shaders only on Vulkan. For Metal and DX12, request
    /// `PASSTHROUGH_SHADERS` as well and supply native shaders for the selected backend.
    /// Check `Context::features()` for `EXPERIMENTAL_MESH_SHADER` before using the pipeline.
    pub mesh_shaders: wgpu::ExperimentalFeatures,
}

impl RunConfig {
    pub(crate) fn device_descriptor(
        &self,
        backend: wgpu::Backend,
        available: wgpu::Features,
        limits: wgpu::Limits,
    ) -> anyhow::Result<wgpu::DeviceDescriptor<'static>> {
        let required_limits = self.required_limits.clone().unwrap_or_else(|| match backend {
            wgpu::Backend::Gl => wgpu::Limits::downlevel_webgl2_defaults(),
            _ => wgpu::Limits::default(),
        });
        let mut descriptor = wgpu::DeviceDescriptor {
            required_features: self.features_for(available)?,
            required_limits: required_limits.using_resolution(limits.clone()),
            ..Default::default()
        };
        if !self.mesh_shaders.is_enabled() {
            return Ok(descriptor);
        }

        let mesh = wgpu::Features::EXPERIMENTAL_MESH_SHADER;
        let passthrough = descriptor
            .required_features
            .contains(wgpu::Features::PASSTHROUGH_SHADERS);
        let mesh_limits = descriptor
            .required_limits
            .clone()
            .using_recommended_minimum_mesh_shader_values()
            .or_better_values_from(&descriptor.required_limits);
        if !available.contains(mesh) || !mesh_limits.check_limits(&limits) {
            log::warn!("Mesh shaders unavailable on {backend:?} with the requested limits");
        } else if backend != wgpu::Backend::Vulkan && !passthrough {
            log::warn!("Mesh shaders on {backend:?} require native passthrough shaders");
        } else {
            descriptor.required_features |= mesh;
            descriptor.required_limits = mesh_limits;
            descriptor.experimental_features = self.mesh_shaders;
        }
        Ok(descriptor)
    }

    fn features_for(&self, available: wgpu::Features) -> anyhow::Result<wgpu::Features> {
        let experimental = wgpu::Features::all_experimental_mask();
        let unsupported = self.required_features & experimental;
        if !unsupported.is_empty() {
            bail!("experimental features can't be required: {unsupported:?}");
        }
        let missing = self.required_features - available;
        if !missing.is_empty() {
            bail!("the graphics adapter lacks required features: {missing:?}");
        }
        Ok(self.required_features | ((self.optional_features & available) - experimental))
    }
}

/// Where in the frame a flow's [`GpuWork`] runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FrameStage {
    /// Before the scene is drawn: the depth buffer holds the last frame's depth.
    BeforeScene,
    /// After the opaque phase, before transparent objects and the GUI.
    AfterOpaque,
    /// After the whole scene, before it is shown.
    AfterScene,
}

impl FrameStage {
    pub const ALL: [FrameStage; 3] = [
        FrameStage::BeforeScene,
        FrameStage::AfterOpaque,
        FrameStage::AfterScene,
    ];
}

/// Recorded on the frame's encoder at a [`FrameStage`]. It may begin any render or compute
/// passes (but not on the colour attachment while it samples `color`, nor on the depth
/// attachment while it samples `depth`).
pub type GpuWork<'a> = Box<dyn 'a + FnOnce(&Context, &FrameTargets<'_>, &mut wgpu::CommandEncoder)>;

/// What a [`GpuWork`] item can read and draw on.
pub struct FrameTargets<'f> {
    pub stage: FrameStage,
    /// Size of the frame's attachments in pixels.
    pub size: [u32; 2],
    /// Samples per pixel of the scene's attachments (anti-aliasing).
    pub sample_count: u32,
    /// Counts frames from 0.
    pub frame_index: u64,
    /// The camera's view-projection this frame, the last frame, and this frame's inverse (for
    /// reconstructing positions from depth and reprojecting into the last frame).
    pub view_proj: Matrix4<f32>,
    pub previous_view_proj: Matrix4<f32>,
    pub inverse_view_proj: Matrix4<f32>,
    /// The depth buffer as a single-sample `Depth32Float` texture to sample: the last frame's in
    /// `BeforeScene`, this frame's afterwards. `None` with anti-aliasing on backends that can't
    /// read multisampled depth (GL).
    pub depth: Option<&'f wgpu::TextureView>,
    /// The scene's depth attachment (with `sample_count` samples), for passes that depth-test
    /// against the scene.
    pub depth_attachment: &'f wgpu::TextureView,
    /// The scene's colour attachment and, with anti-aliasing, the texture it resolves into: a
    /// pass that draws onto the scene uses both, with `LoadOp::Load`. Drawing in `BeforeScene`
    /// is pointless: the scene clears it.
    pub color_attachment: &'f wgpu::TextureView,
    pub color_resolve: Option<&'f wgpu::TextureView>,
    /// The format of the colour attachment (an sRGB format).
    pub color_format: wgpu::TextureFormat,
    /// This frame's colour as a texture (scene targets enabled): what is drawn so far, after
    /// the opaque phase and after the scene.
    pub color: Option<&'f wgpu::TextureView>,
    /// The last frame's finished colour (scene targets enabled with `previous_color`).
    pub previous_color: Option<&'f wgpu::TextureView>,
    /// Only in BeforeScene, paired with previous_view_proj. Absent on cuts and resize.
    pub previous_lighting: Option<&'f wgpu::TextureView>,
    /// Opaque lighting attachment for late draws in AfterOpaque. Load and preserve it.
    pub lighting: Option<&'f wgpu::TextureView>,
}

/// CustomLit writes linear RGB and device depth in alpha. A depth of 1 means sky.
/// One texture suffices because the previous frame is consumed before opaque rendering.
pub const LIGHTING_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba32Float;

impl Context {
    /// Request before building CustomLit pipelines. Currently single-sample only.
    pub fn enable_lighting_history(&mut self) {
        self.frame.lighting_requested = true;
    }

    pub fn lighting_enabled(&self) -> bool {
        self.frame.lighting_requested && self.anti_aliasing.sample_count() == 1
    }

    /// The matrix for the last completed lighting pass, in that frame's render space.
    pub fn previous_lighting_view(&self) -> Option<Matrix4<f32>> {
        self.frame.lighting_view
    }
}

/// Opt-in render targets the engine keeps (`Context::enable_scene_targets`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SceneTargets {
    /// Keep the last frame's colour readable (`FrameTargets::previous_color`).
    pub previous_color: bool,
}

/// The engine's per-frame bookkeeping and the textures and pipelines the stages need, made the
/// first time they are needed.
#[derive(Debug, Default)]
pub(crate) struct FrameState {
    pub temporal: Option<crate::temporal::Temporal>,
    pub frame_index: u64,
    pub previous_view_proj: Option<Matrix4<f32>>,
    /// Whether the backend can sample multisampled depth (not on GL).
    pub ms_depth_readable: bool,
    pub scene_targets: Option<SceneTargets>,
    pub lighting_requested: bool,
    pub lighting: Option<wgpu::TextureView>,
    pub lighting_view: Option<Matrix4<f32>>,
    /// Two colour textures: the scene draws into `scene[current]`, the other holds the last
    /// frame's colour.
    pub scene: Option<[Texture; 2]>,
    pub current: usize,
    pub previous_valid: bool,
    /// The single-sample copy of a multisampled depth buffer.
    pub resolved_depth: Option<Texture>,
    pub blit: Option<FullscreenPipeline>,
    pub depth_resolve: Option<FullscreenPipeline>,
}

/// A fullscreen-triangle pipeline that reads one texture.
#[derive(Debug)]
pub(crate) struct FullscreenPipeline {
    pub pipeline: wgpu::RenderPipeline,
    pub layout: wgpu::BindGroupLayout,
}

const BLIT_WGSL: &str = "
@group(0) @binding(0) var source: texture_2d<f32>;

@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let uv = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4<f32>(uv * 2.0 - 1.0, 0.0, 1.0);
}

@fragment
fn fs_main(@builtin(position) p: vec4<f32>) -> @location(0) vec4<f32> {
    return textureLoad(source, vec2<i32>(p.xy), 0);
}
";

const DEPTH_RESOLVE_WGSL: &str = "
@group(0) @binding(0) var source: texture_depth_multisampled_2d;

@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let uv = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4<f32>(uv * 2.0 - 1.0, 0.0, 1.0);
}

@fragment
fn fs_main(@builtin(position) p: vec4<f32>) -> @builtin(frag_depth) f32 {
    return textureLoad(source, vec2<i32>(p.xy), 0);
}
";

impl FrameState {
    pub fn prepare_lighting(&mut self, device: &wgpu::Device, size: [u32; 2], enabled: bool) {
        if !enabled {
            self.lighting = None;
            self.lighting_view = None;
            return;
        }
        if self.lighting.as_ref().is_some_and(|view| {
            let t = view.texture();
            [t.width(), t.height()] == size
        }) {
            return;
        }
        self.lighting_view = None;
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("linear lighting and depth"),
            size: wgpu::Extent3d {
                width: size[0],
                height: size[1],
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: LIGHTING_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        self.lighting = Some(texture.create_view(&Default::default()));
    }

    /// The scene's colour textures for an attachment of `size` and `format`, made or remade
    /// when either changed (the last frame's colour is lost then).
    pub fn scene_textures(
        &mut self,
        device: &wgpu::Device,
        size: [u32; 2],
        format: wgpu::TextureFormat,
    ) {
        let fits = self.scene.as_ref().is_some_and(|[a, _]| {
            let s = a.texture.size();
            [s.width, s.height] == size && a.texture.format() == format
        });
        if fits {
            return;
        }
        let make = |label| {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width: size[0],
                    height: size[1],
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            Texture {
                texture,
                view,
                sampler: None,
            }
        };
        self.temporal = None;
        self.scene = Some([make("scene colour A"), make("scene colour B")]);
        self.previous_valid = false;
    }

    /// The single-sample depth texture a multisampled depth buffer of `size` is resolved into.
    pub fn resolved_depth(&mut self, device: &wgpu::Device, size: [u32; 2]) -> &Texture {
        let fits = self.resolved_depth.as_ref().is_some_and(|t| {
            let s = t.texture.size();
            [s.width, s.height] == size
        });
        if !fits {
            self.resolved_depth = Some(Texture::create_depth_texture(
                device,
                size,
                "resolved depth",
                1,
            ));
        }
        self.resolved_depth.as_ref().expect("made above")
    }

    pub fn blit(
        &mut self,
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
    ) -> &FullscreenPipeline {
        self.blit.get_or_insert_with(|| {
            fullscreen_pipeline(
                device,
                "scene blit",
                BLIT_WGSL,
                wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                Some(format),
            )
        })
    }

    pub fn depth_resolve(&mut self, device: &wgpu::Device) -> &FullscreenPipeline {
        self.depth_resolve.get_or_insert_with(|| {
            fullscreen_pipeline(
                device,
                "depth resolve",
                DEPTH_RESOLVE_WGSL,
                wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Depth,
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: true,
                },
                None,
            )
        })
    }

    /// The camera matrices for this frame's targets: this frame's, the last frame's (this one's
    /// in the first frame), and the inverse.
    pub fn matrices(&self, view_proj: Matrix4<f32>) -> (Matrix4<f32>, Matrix4<f32>, Matrix4<f32>) {
        let inverse = view_proj.invert().unwrap_or(Matrix4::identity());
        (
            view_proj,
            self.previous_view_proj.unwrap_or(view_proj),
            inverse,
        )
    }

    /// Ends the frame: counts it, keeps its matrix, and swaps the scene textures.
    pub fn finish(&mut self, view_proj: Matrix4<f32>) {
        self.frame_index += 1;
        if let Some(t) = &mut self.temporal {
            t.valid = true;
        }
        self.previous_view_proj = Some(view_proj);
        if self.scene.is_some() {
            self.current = 1 - self.current;
            self.previous_valid = true;
        }
    }
}

/// Records a fullscreen triangle with `pipeline` reading `source` into a new render pass on
/// `color` (with `LoadOp::Clear` of nothing: every pixel is written) or `depth`.
pub(crate) fn fullscreen_pass(
    device: &wgpu::Device,
    encoder: &mut wgpu::CommandEncoder,
    pipeline: &FullscreenPipeline,
    source: &wgpu::TextureView,
    color: Option<&wgpu::TextureView>,
    depth: Option<&wgpu::TextureView>,
) {
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("fullscreen source"),
        layout: &pipeline.layout,
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::TextureView(source),
        }],
    });
    let color_attachments = [color.map(|view| wgpu::RenderPassColorAttachment {
        view,
        resolve_target: None,
        ops: wgpu::Operations {
            load: wgpu::LoadOp::Load,
            store: wgpu::StoreOp::Store,
        },
        depth_slice: None,
    })];
    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("fullscreen"),
        color_attachments: if color.is_some() {
            &color_attachments
        } else {
            &[]
        },
        depth_stencil_attachment: depth.map(|view| wgpu::RenderPassDepthStencilAttachment {
            view,
            depth_ops: Some(wgpu::Operations {
                load: wgpu::LoadOp::Load,
                store: wgpu::StoreOp::Store,
            }),
            stencil_ops: None,
        }),
        occlusion_query_set: None,
        timestamp_writes: None,
        ..Default::default()
    });
    pass.set_pipeline(&pipeline.pipeline);
    pass.set_bind_group(0, &bind_group, &[]);
    pass.draw(0..3, 0..1);
}

fn fullscreen_pipeline(
    device: &wgpu::Device,
    label: &str,
    wgsl: &str,
    source: wgpu::BindingType,
    color: Option<wgpu::TextureFormat>,
) -> FullscreenPipeline {
    let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some(label),
        entries: &[wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: source,
            count: None,
        }],
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(label),
        bind_group_layouts: &[Some(&layout)],
        immediate_size: 0,
    });
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(wgsl.into()),
    });
    let targets = [color.map(|format| wgpu::ColorTargetState {
        format,
        blend: None,
        write_mask: wgpu::ColorWrites::ALL,
    })];
    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs_main"),
            buffers: &[],
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs_main"),
            targets: if color.is_some() { &targets } else { &[] },
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        }),
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            ..Default::default()
        },
        depth_stencil: color.is_none().then(|| wgpu::DepthStencilState {
            format: Texture::DEPTH_FORMAT,
            depth_write_enabled: Some(true),
            depth_compare: Some(wgpu::CompareFunction::Always),
            stencil: wgpu::StencilState::default(),
            bias: wgpu::DepthBiasState::default(),
        }),
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    });
    FullscreenPipeline { pipeline, layout }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devices_get_every_required_feature_and_the_optional_ones_available() {
        let config = RunConfig {
            required_features: wgpu::Features::DEPTH_CLIP_CONTROL,
            optional_features: wgpu::Features::TIMESTAMP_QUERY
                | wgpu::Features::INDIRECT_FIRST_INSTANCE,
            ..Default::default()
        };
        let available =
            wgpu::Features::DEPTH_CLIP_CONTROL | wgpu::Features::INDIRECT_FIRST_INSTANCE;
        assert_eq!(
            config.features_for(available).unwrap(),
            wgpu::Features::DEPTH_CLIP_CONTROL | wgpu::Features::INDIRECT_FIRST_INSTANCE
        );
        let error = config
            .features_for(wgpu::Features::INDIRECT_FIRST_INSTANCE)
            .unwrap_err()
            .to_string();
        assert!(error.contains("DEPTH_CLIP_CONTROL"), "{error}");
        assert_eq!(
            RunConfig::default()
                .features_for(wgpu::Features::all())
                .unwrap(),
            wgpu::Features::empty()
        );
        let everything = RunConfig {
            optional_features: wgpu::Features::all(),
            ..RunConfig::default()
        };
        let granted = everything.features_for(wgpu::Features::all()).unwrap();
        assert!(!granted.is_empty());
        assert!(
            granted
                .intersection(wgpu::Features::all_experimental_mask())
                .is_empty()
        );
        let experimental = RunConfig {
            required_features: wgpu::Features::EXPERIMENTAL_RAY_QUERY,
            ..RunConfig::default()
        };
        assert!(experimental.features_for(wgpu::Features::all()).is_err());
    }

    #[test]
    fn mesh_pipelines_need_a_shader_path_and_sufficient_limits() {
        use wgpu::{Backend, Features, Limits};

        let mesh = Features::EXPERIMENTAL_MESH_SHADER;
        let native = Features::PASSTHROUGH_SHADERS;
        let limits = Limits::default().using_recommended_minimum_mesh_shader_values();
        let mut config = RunConfig {
            // SAFETY: this test only inspects descriptors and never creates a device.
            mesh_shaders: unsafe { wgpu::ExperimentalFeatures::enabled() },
            ..Default::default()
        };
        let check = |config: &RunConfig, backend, available, limits, enabled: bool| {
            let desc = config.device_descriptor(backend, available, limits).unwrap();
            assert_eq!(desc.required_features.contains(mesh), enabled);
            assert_eq!(desc.experimental_features.is_enabled(), enabled);
        };
        check(&RunConfig::default(), Backend::Vulkan, mesh, limits.clone(), false);
        check(&config, Backend::Vulkan, mesh, limits.clone(), true);
        check(&config, Backend::Vulkan, mesh, Limits::default(), false);
        check(&config, Backend::BrowserWebGpu, native, limits.clone(), false);
        for backend in [Backend::Metal, Backend::Dx12] {
            config.optional_features = Features::empty();
            check(&config, backend, mesh | native, limits.clone(), false);
            config.optional_features = native;
            check(&config, backend, mesh, limits.clone(), false);
            check(&config, backend, mesh | native, limits.clone(), true);
        }
    }

    #[test]
    fn the_first_frame_uses_its_own_matrix_as_the_last_one() {
        let mut state = FrameState::default();
        let a = Matrix4::from_scale(2.0);
        let (now, before, inverse) = state.matrices(a);
        assert_eq!((now, before), (a, a));
        assert_eq!(inverse, Matrix4::from_scale(0.5));
        state.finish(a);
        let b = Matrix4::from_scale(4.0);
        assert_eq!(state.matrices(b).1, a);
        assert_eq!(state.frame_index, 1);
    }
}
