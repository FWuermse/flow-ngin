use std::sync::Arc;

use cgmath::num_traits::ToPrimitive;
use wgpu::{ExperimentalFeatures, util::DeviceExt};
use winit::{dpi::PhysicalPosition, window::Window};

use crate::{
    camera::{self, CameraResources, CameraUniform, Projection},
    data_structures::{instance::Instance, texture},
    frame::{FrameState, RunConfig, SceneTargets},
    pick::PickId,
    pipelines::{
        basic::mk_basic_pipeline,
        gui::{mk_gui_pipeline, mk_screen_size_bind_group, mk_screen_size_bind_group_layout},
        light::{LightResources, LightUniform, LightUpdate, mk_light_pipeline},
        pick::mk_pick_pipeline,
        pick_gui::mk_gui_pick_pipeline,
        terrain::mk_terrain_pipeline,
        transparent::mk_transparent_pipeline,
    },
    render::Render,
};

pub trait GPUResource<'a, 'pass> {
    fn write_to_buffer(&mut self, queue: &wgpu::Queue, device: &wgpu::Device);
    /// Can be used for chunk based lazy loading of open world applications
    /// to keep floats small in scene calculations.
    fn write_to_buffer_offset(
        &mut self,
        queue: &wgpu::Queue,
        device: &wgpu::Device,
        offset: &Instance,
    );
    fn get_render(&'a self) -> Render<'a, 'pass>;
}
#[cfg(feature = "integration-tests")]
impl<'a, 'pass> GPUResource<'a, 'pass> for Box<dyn GPUResource<'a, 'pass> + Send> {
    fn write_to_buffer(&mut self, queue: &wgpu::Queue, device: &wgpu::Device) {
        (**self).write_to_buffer(queue, device);
    }

    fn write_to_buffer_offset(
        &mut self,
        queue: &wgpu::Queue,
        device: &wgpu::Device,
        offset: &Instance,
    ) {
        (**self).write_to_buffer_offset(queue, device, offset);
    }

    fn get_render(&'a self) -> Render<'a, 'pass> {
        (**self).get_render()
    }
}
#[cfg(feature = "integration-tests")]
impl<'a, 'pass> From<&'a Box<dyn GPUResource<'a, 'pass>>> for Render<'a, 'pass> {
    fn from(val: &'a Box<dyn GPUResource<'a, 'pass>>) -> Self {
        val.get_render()
    }
}
#[cfg(feature = "integration-tests")]
impl<'a, 'pass> GPUResource<'a, 'pass> for Box<dyn GPUResource<'a, 'pass>> {
    fn write_to_buffer(&mut self, queue: &wgpu::Queue, device: &wgpu::Device) {
        (**self).write_to_buffer(queue, device);
    }

    fn write_to_buffer_offset(
        &mut self,
        queue: &wgpu::Queue,
        device: &wgpu::Device,
        offset: &Instance,
    ) {
        (**self).write_to_buffer_offset(queue, device, offset);
    }

    fn get_render(&'a self) -> Render<'a, 'pass> {
        (**self).get_render()
    }
}

/// Anti-aliasing mode for the rendering pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AntiAliasing {
    None,
    MSAA4x,
}

impl AntiAliasing {
    pub fn sample_count(self) -> u32 {
        match self {
            AntiAliasing::None => 1,
            AntiAliasing::MSAA4x => 4,
        }
    }
}

#[derive(Debug)]
pub enum MouseButtonState {
    Right,
    Left,
    None,
}

#[derive(Debug)]
pub struct MouseState {
    pub coords: PhysicalPosition<f64>,
    pub prev_coords: PhysicalPosition<f64>,
    pub pressed: MouseButtonState,
    pub selection: Option<PickId>,
}
impl MouseState {
    pub(crate) fn toggle(&mut self, pick_id: PickId) {
        self.selection = self
            .selection
            .is_none_or(|id| id != pick_id)
            .then_some(pick_id);
    }
}

#[derive(Debug)]
pub struct Pipelines {
    pub light: wgpu::RenderPipeline,
    pub basic: wgpu::RenderPipeline,
    pub basic_cw: wgpu::RenderPipeline,
    pub basic_tiled: wgpu::RenderPipeline,
    pub basic_tiled_cw: wgpu::RenderPipeline,
    pub pick: wgpu::RenderPipeline,
    pub gui: wgpu::RenderPipeline,
    pub transparent: wgpu::RenderPipeline,
    pub terrain: wgpu::RenderPipeline,
    pub flat_pick: wgpu::RenderPipeline,
}

#[derive(Debug)]
pub struct ScreenSizeResources {
    pub buffer: wgpu::Buffer,
    pub bind_group: wgpu::BindGroup,
    pub bind_group_layout: wgpu::BindGroupLayout,
}

/// A depth attachment of `size` with `sample_count` samples.
pub(crate) fn scene_depth_texture(
    device: &wgpu::Device,
    frame: &FrameState,
    size: [u32; 2],
    sample_count: u32,
) -> texture::Texture {
    let mut usage = texture::Texture::depth_usage(sample_count);
    if sample_count > 1 && frame.ms_depth_readable {
        usage |= wgpu::TextureUsages::TEXTURE_BINDING;
    }
    texture::Texture::create_depth_texture_with_usage(
        device,
        size,
        "depth_texture",
        sample_count,
        usage,
    )
}

#[derive(Debug)]
pub struct Context {
    pub window: Arc<Window>,
    pub(crate) depth_texture: texture::Texture,
    /// The stages' bookkeeping and textures (`frame.rs`).
    pub(crate) frame: FrameState,
    pub(crate) downlevel: wgpu::DownlevelCapabilities,
    pub(crate) msaa_view: Option<wgpu::TextureView>,
    pub anti_aliasing: AntiAliasing,
    pub tick_duration_millis: u64,
    pub clear_colour: wgpu::Color,
    pub surface: wgpu::Surface<'static>,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub mouse: MouseState,
    pub config: wgpu::SurfaceConfiguration,
    pub camera: CameraResources,
    pub projection: Projection,
    pub light: LightResources,
    /// Called once per successful frame update, before flows' `on_update` hooks.
    /// Set during `on_init` or via `Out::Configure`. Use `LightUpdate::default()`
    /// to restore the built-in orbit, or a no-op callback to keep the light static.
    pub light_update: LightUpdate,
    pub pipelines: Pipelines,
    pub screen_size: ScreenSizeResources,
    #[cfg(feature = "audio")]
    pub audio: crate::audio::Audio,
}
impl Context {
    pub(crate) async fn new(
        window: Arc<Window>,
        run_config: &RunConfig,
    ) -> Result<Self, anyhow::Error> {
        let size = window.inner_size();

        let instance_descriptor = wgpu::InstanceDescriptor {
            #[cfg(not(target_arch = "wasm32"))]
            backends: wgpu::Backends::PRIMARY.with_env(),
            #[cfg(target_arch = "wasm32")]
            backends: wgpu::Backends::BROWSER_WEBGPU | wgpu::Backends::GL,
            flags: wgpu::InstanceFlags::default(),
            memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
            backend_options: wgpu::BackendOptions::default(),
            // Only read by the GL backend, which needs it to create surfaces on Wayland.
            #[cfg(not(target_arch = "wasm32"))]
            display: Some(Box::new(window.clone())),
            #[cfg(target_arch = "wasm32")]
            display: None,
        };
        #[cfg(not(target_arch = "wasm32"))]
        let instance = wgpu::Instance::new(instance_descriptor);
        // Probe for an adapter before acquiring a canvas context: navigator.gpu
        // can exist even when the browser cannot provide a WebGPU adapter.
        #[cfg(target_arch = "wasm32")]
        let instance = wgpu::util::new_instance_with_webgpu_detection(instance_descriptor).await;

        let surface = instance.create_surface(window.clone())?;

        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::default(),
                compatible_surface: Some(&surface),
                force_fallback_adapter: false,
                ..Default::default()
            })
            .await?;
        let backend = adapter.get_info().backend;
        log::info!("Graphics backend: {backend:?}");
        let required_features = run_config.features_for(adapter.features())?;
        let downlevel = adapter.get_downlevel_capabilities();
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: None,
                required_features,
                required_limits: run_config
                    .required_limits
                    .clone()
                    .unwrap_or_else(|| {
                        if backend == wgpu::Backend::Gl {
                            wgpu::Limits::downlevel_webgl2_defaults()
                        } else {
                            wgpu::Limits::default()
                        }
                    })
                    .using_resolution(adapter.limits()),
                memory_hints: Default::default(),
                trace: wgpu::Trace::Off,
                experimental_features: ExperimentalFeatures::disabled(),
            })
            .await?;

        let surface_caps = surface.get_capabilities(&adapter);
        // Shaders output linear colors and rely on an sRGB render target for gamma encoding.
        // Browser WebGPU only offers non-sRGB canvas formats (e.g. Bgra8Unorm on Windows), so
        // we keep the surface format as is and render through an sRGB view of it instead.
        // Pipelines and render targets must use `config.format.add_srgb_suffix()`.
        let surface_format = surface_caps
            .formats
            .iter()
            .copied()
            // Preferrably choose Rgba over Bgra because the image library can only handle Rgba natively (conversion is somewhat expensive in integration tests)
            .find(|f| f.is_srgb() && format!("{:?}", f).starts_with('R'))
            .or(surface_caps.formats.iter().copied().find(|f| f.is_srgb()))
            .unwrap_or(surface_caps.formats[0]);
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: surface_format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width: size.width,
            height: size.height,
            present_mode: surface_caps.present_modes[0],
            alpha_mode: surface_caps.alpha_modes[0],
            view_formats: if surface_format.is_srgb() {
                vec![]
            } else {
                vec![surface_format.add_srgb_suffix()]
            },
            desired_maximum_frame_latency: 2,
        };

        // right/left, height, forward/backward - y axis rotation (turn head left/right) - x axis rotation (head up/down)
        let camera = camera::Camera::new((0.0, 30.0, 20.0), cgmath::Deg(-90.0), cgmath::Deg(-60.0));
        let projection =
            camera::Projection::new(config.width, config.height, cgmath::Deg(45.0), 0.1, 500.0)?;
        let camera_controller = camera::CameraController::new(10.0, 0.4);

        let mut camera_uniform = CameraUniform::new();

        camera_uniform.update_view_proj(&camera, &projection);

        let camera_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("Camera Buffer"),
            contents: bytemuck::cast_slice(&[camera_uniform]),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });

        let camera_bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                entries: &[wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                }],
                label: Some("camera_bind_group_layout"),
            });

        let bind_group_layout = camera_bind_group_layout.clone();

        let camera_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            layout: &camera_bind_group_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: camera_buffer.as_entire_binding(),
            }],
            label: Some("camera_bind_group"),
        });

        let camera = CameraResources {
            camera,
            controller: Box::new(camera_controller),
            uniform: camera_uniform,
            buffer: camera_buffer,
            bind_group: camera_bind_group,
            bind_group_layout,
        };

        let anti_aliasing = AntiAliasing::None;
        let sample_count = anti_aliasing.sample_count();
        let frame = FrameState {
            ms_depth_readable: backend != wgpu::Backend::Gl,
            ..FrameState::default()
        };
        let depth_texture =
            scene_depth_texture(&device, &frame, [config.width, config.height], sample_count);

        let msaa_view = if sample_count > 1 {
            Some(texture::Texture::create_msaa_texture(
                &device,
                &config,
                sample_count,
            ))
        } else {
            None
        };

        let light_uniform = LightUniform {
            position: [8.0, 80.0, 50.0],
            ambient_strength: 0.1,
            color: [1.0, 1.0, 1.0],
            _padding2: 0,
        };

        let light = LightResources::new(light_uniform, None, &device);

        let clear_colour = wgpu::Color {
            r: 0.1,
            g: 0.2,
            b: 0.2,
            a: 1.0,
        };

        // Screen size uniform is shared by GUI and GUI pick pipelines
        let screen_size_data = [config.width as f32, config.height as f32, 0.0f32, 0.0f32];
        let screen_size_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("Screen Size Uniform Buffer"),
            contents: bytemuck::cast_slice(&screen_size_data),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });
        let screen_size_bind_group_layout = mk_screen_size_bind_group_layout(&device);
        let screen_size_bind_group =
            mk_screen_size_bind_group(&device, &screen_size_buffer, &screen_size_bind_group_layout);
        let screen_size = ScreenSizeResources {
            buffer: screen_size_buffer,
            bind_group: screen_size_bind_group,
            bind_group_layout: screen_size_bind_group_layout,
        };

        // Generate pipelines once so they can be reused without being initialized every frame
        let light_pipeline = mk_light_pipeline(
            &device,
            &config,
            &light.bind_group_layout,
            &camera.bind_group_layout,
            sample_count,
        );
        let basic_pipeline = mk_basic_pipeline(
            &device,
            &config,
            wgpu::FrontFace::Ccw,
            false,
            &light.bind_group_layout,
            &camera.bind_group_layout,
            sample_count,
        );
        let basic_cw_pipeline = mk_basic_pipeline(
            &device,
            &config,
            wgpu::FrontFace::Cw,
            false,
            &light.bind_group_layout,
            &camera.bind_group_layout,
            sample_count,
        );
        let basic_tiled_pipeline = mk_basic_pipeline(
            &device,
            &config,
            wgpu::FrontFace::Ccw,
            true,
            &light.bind_group_layout,
            &camera.bind_group_layout,
            sample_count,
        );
        let basic_tiled_cw_pipeline = mk_basic_pipeline(
            &device,
            &config,
            wgpu::FrontFace::Cw,
            true,
            &light.bind_group_layout,
            &camera.bind_group_layout,
            sample_count,
        );
        let pick_pipeline = mk_pick_pipeline(&device, &camera.bind_group_layout);
        let gui_pipeline = mk_gui_pipeline(
            &device,
            &config,
            &screen_size.bind_group_layout,
            sample_count,
        );
        let gui_pick_pipeline = mk_gui_pick_pipeline(&device, &screen_size.bind_group_layout);
        let transparent_pipeline = mk_transparent_pipeline(
            &device,
            &config,
            &light.bind_group_layout,
            &camera.bind_group_layout,
            sample_count,
        );
        let terrain_pipeline = mk_terrain_pipeline(
            &device,
            &config,
            &camera.bind_group_layout,
            &light.bind_group_layout,
            sample_count,
            8,
        );
        let pipelines = Pipelines {
            basic: basic_pipeline,
            basic_cw: basic_cw_pipeline,
            basic_tiled: basic_tiled_pipeline,
            basic_tiled_cw: basic_tiled_cw_pipeline,
            gui: gui_pipeline,
            flat_pick: gui_pick_pipeline,
            light: light_pipeline,
            pick: pick_pipeline,
            transparent: transparent_pipeline,
            terrain: terrain_pipeline,
        };
        let mouse = MouseState {
            coords: (0.0, 0.0).into(),
            prev_coords: (0.0, 0.0).into(),
            pressed: MouseButtonState::None,
            selection: None,
        };
        let tick_duration_millis = 500;

        Ok(Self {
            anti_aliasing,
            #[cfg(feature = "audio")]
            audio: crate::audio::Audio::new(),
            camera,
            clear_colour,
            config,
            depth_texture,
            device,
            downlevel,
            frame,
            light,
            light_update: LightUpdate::default(),
            mouse,
            msaa_view,
            pipelines,
            projection,
            queue,
            screen_size,
            surface,
            tick_duration_millis,
            window,
        })
    }

    /// The device's features: the required and the available optional ones (`RunConfig`).
    pub fn features(&self) -> wgpu::Features {
        self.device.features()
    }

    /// The device's limits.
    pub fn limits(&self) -> wgpu::Limits {
        self.device.limits()
    }

    /// What the device can do beyond WebGL2 (compute, indirect draws, …).
    pub fn downlevel_flags(&self) -> wgpu::DownlevelFlags {
        self.downlevel.flags
    }

    /// Whether the device runs compute shaders (not on WebGL2).
    pub fn supports_compute(&self) -> bool {
        self.downlevel
            .flags
            .contains(wgpu::DownlevelFlags::COMPUTE_SHADERS)
    }

    /// Keeps the scene's colour as textures (`FrameTargets::color`, and with `previous_color`
    /// the last frame's): the scene is drawn into engine-owned textures and copied to the screen.
    pub fn enable_scene_targets(&mut self, targets: SceneTargets) {
        self.frame.scene_targets = Some(targets);
    }

    /// The format of the scene's colour attachment, for pipelines that draw onto it.
    pub fn scene_format(&self) -> wgpu::TextureFormat {
        self.config.format.add_srgb_suffix()
    }

    /// A depth attachment for the screen with the current anti-aliasing, readable in the frame
    /// stages where the backend allows.
    pub(crate) fn scene_depth_texture(&self) -> texture::Texture {
        scene_depth_texture(
            &self.device,
            &self.frame,
            [self.config.width, self.config.height],
            self.anti_aliasing.sample_count(),
        )
    }

    /// Switch anti-aliasing mode at runtime, rebuilding all affected GPU state.
    pub fn configure_anti_aliasing(&mut self, aa: AntiAliasing) {
        self.anti_aliasing = aa;
        let sample_count = aa.sample_count();

        self.depth_texture = self.scene_depth_texture();

        self.msaa_view = if sample_count > 1 {
            Some(texture::Texture::create_msaa_texture(
                &self.device,
                &self.config,
                sample_count,
            ))
        } else {
            None
        };

        self.pipelines = Pipelines {
            light: mk_light_pipeline(
                &self.device,
                &self.config,
                &self.light.bind_group_layout,
                &self.camera.bind_group_layout,
                sample_count,
            ),
            basic: mk_basic_pipeline(
                &self.device,
                &self.config,
                wgpu::FrontFace::Ccw,
                false,
                &self.light.bind_group_layout,
                &self.camera.bind_group_layout,
                sample_count,
            ),
            basic_cw: mk_basic_pipeline(
                &self.device,
                &self.config,
                wgpu::FrontFace::Cw,
                false,
                &self.light.bind_group_layout,
                &self.camera.bind_group_layout,
                sample_count,
            ),
            basic_tiled: mk_basic_pipeline(
                &self.device,
                &self.config,
                wgpu::FrontFace::Ccw,
                true,
                &self.light.bind_group_layout,
                &self.camera.bind_group_layout,
                sample_count,
            ),
            basic_tiled_cw: mk_basic_pipeline(
                &self.device,
                &self.config,
                wgpu::FrontFace::Cw,
                true,
                &self.light.bind_group_layout,
                &self.camera.bind_group_layout,
                sample_count,
            ),
            pick: mk_pick_pipeline(&self.device, &self.camera.bind_group_layout),
            gui: mk_gui_pipeline(
                &self.device,
                &self.config,
                &self.screen_size.bind_group_layout,
                sample_count,
            ),
            transparent: mk_transparent_pipeline(
                &self.device,
                &self.config,
                &self.light.bind_group_layout,
                &self.camera.bind_group_layout,
                sample_count,
            ),
            terrain: mk_terrain_pipeline(
                &self.device,
                &self.config,
                &self.camera.bind_group_layout,
                &self.light.bind_group_layout,
                sample_count,
                8,
            ),
            flat_pick: mk_gui_pick_pipeline(&self.device, &self.screen_size.bind_group_layout),
        };
    }

    pub fn ray_to_floor(&self) -> Option<cgmath::Point2<f32>> {
        self.camera
            .camera
            .cast_ray_from_mouse(
                self.mouse.coords,
                self.config.width.to_f32()?,
                self.config.height.to_f32()?,
                &self.projection,
            )
            .intersect_with_floor()
    }
}

#[derive(Clone)]
pub struct InitContext {
    pub queue: wgpu::Queue,
    pub device: wgpu::Device,
    /// Decodes sound files (`decoder.decode(bytes).await`).
    #[cfg(feature = "audio")]
    pub audio: crate::audio::Decoder,
}
impl From<&Context> for InitContext {
    fn from(ctx: &Context) -> Self {
        Self {
            // Queue and Device can be cloned as they're internally handled as Arc
            queue: ctx.queue.clone(),
            device: ctx.device.clone(),
            #[cfg(feature = "audio")]
            audio: ctx.audio.decoder(),
        }
    }
}
