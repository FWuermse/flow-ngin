//! Flow control and application event loop.
//!
//! This module provides the main event loop and flow abstraction for the game engine.
//! A "flow" represents a scene or game state that handles user input, updates simulation,
//! and provides renderable objects each frame. The engine manages multiple active flows
//! and coordinates rendering, picking, and event distribution.
//!
//! # User-facing types
//!
//! - [`GraphicsFlow<S, E>`] is the trait for scenes/states that handle events and rendering
//! - [`Out<S, E>`] is the output type for async event handling and context configuration
//!
//! # Lifecycle Flow
//!
//! The event loop follows this pattern each frame:
//! 1. Collect window/device events
//! 2. Call `on_<device/window/custom>_event` on all flows for event distribution
//! 3. Update flow state (via `on_update` / `on_tick`)
//! 4. Call flows' `get_render()` to collect renderable objects
//! 5. Perform picking if mouse clicked
//! 6. Render to frame buffer using batched pipelines
//! 7. Present frame

use std::{collections::HashSet, fmt::Debug, iter, pin::Pin, sync::Arc};

use instant::{Duration, Instant};

#[cfg(feature = "integration-tests")]
use tokio::runtime::Runtime;
use winit::{
    application::ApplicationHandler,
    event::{DeviceEvent, DeviceId, MouseButton, WindowEvent},
    event_loop::{ActiveEventLoop, EventLoop},
    window::Window,
};

use crate::{
    context::{Context, InitContext, MouseButtonState},
    data_structures::model::{DrawLight, DrawModel},
    frame::{FrameStage, FrameTargets, GpuWork, RunConfig},
    loading::Startup,
    pick::{PickId, draw_to_pick_buffer},
    pipelines::transparent::{
        TransparencyUniform, mk_transparency_bind_group, mk_transparency_bind_group_layout,
    },
    render::{Flat, Geometry, Instanced, Render},
    resources::{Asset, LoadErr, load_assets},
};
use wgpu::util::DeviceExt;

#[cfg(target_arch = "wasm32")]
use wasm_bindgen::prelude::*;

///
/// This is the Output Type for every lifecycle hook where the user can pass async events that are
/// handled according to the platform you're running on.
///
/// `Out::FutEvent` can be used to resolve a future of an Event that is put in the Event Queue after
/// being resolved. The caller is responsible for handling the event later on and it will have no
/// side effects unless handled.
///
/// `Out::FutFn` can be used to directly modify the state and the mutation is handled internally with
/// no further action required by the callee but is blocking on non-wasn environments.
///
/// `Out::Configure` can be used to modify the Context during runtime for instance to change the tick
/// speed or the clear colour.
///
/// `Out::Forward` passes an event returned from `on_custom_events` it hands the event to the
/// next flow sequentially. From any other hook it is discarded.
///
/// `Out::Audio` (feature `audio`) plays or controls sounds.
///
/// `Empty` is the default output used when no eventing/futures need to be handled.
///
pub enum Out<S, E>
where
    E: Send,
{
    #[cfg(not(target_arch = "wasm32"))]
    FutEvent(Vec<Box<dyn Future<Output = E> + Send>>),
    #[cfg(target_arch = "wasm32")]
    FutEvent(Vec<Box<dyn Future<Output = E>>>),
    FutFn(Vec<Box<dyn Future<Output = Box<dyn FnOnce(&mut S)>>>>),
    /// Load an asset and deliver it to this flow once finished
    Load {
        path: String,
        pick_id: PickId,
    },
    /// Load all entries concurrently.
    /// Any failures discard successful
    /// assets and return all errors.
    LoadBatch {
        paths: Vec<(String, PickId)>,
        event: E,
    },
    Configure(Box<dyn FnOnce(&mut Context)>),
    /// In `on_custom_events`: pass the event to the next flow.
    Forward(E),
    /// Play or control a sound.
    #[cfg(feature = "audio")]
    Audio(crate::audio::AudioCmd),
    Composed(Vec<Out<S, E>>),
    Empty,
}

impl<S, E: Send> Out<S, E> {
    /// Plays the sound file at `path` (relative to `assets/`) once at full volume.
    #[cfg(feature = "audio")]
    pub fn play(path: impl Into<String>) -> Self {
        Self::Audio(crate::audio::AudioCmd::play(path))
    }
}

#[cfg(feature = "audio")]
impl<S, E: Send> From<crate::audio::AudioCmd> for Out<S, E> {
    fn from(cmd: crate::audio::AudioCmd) -> Self {
        Self::Audio(cmd)
    }
}

impl<S, E: Send> Default for Out<S, E> {
    fn default() -> Self {
        Self::Empty
    }
}

#[cfg(feature = "integration-tests")]
pub enum ImageTestResult {
    Passed,
    Waiting,
    Failed,
}

/// Trait for implementing a renderable scene or game state.
///
/// A `GraphicsFlow` manages a self-contained portion of the application:
/// rendering, input handling, animations, and state updates. The engine
/// coordinates multiple flows, passes events to them, and composes their renders.
///
/// # Lifecycle
///
/// 1. `on_init()` is called once when the flow is created; configure context (camera, clear color, etc.)
/// 2. `on_window_events()` and `on_device_events()` are called for each winit input event
/// 3. `on_update()` is called every frame
/// 4. `on_tick()` is called every `tick_duration_millis`
/// 5. `on_click()` is called when an object with this flow's ID is clicked
/// 6. `on_custom_events()` is called for custom application events
/// 7. `on_render()` is called each frame and specifies how to render `self`
/// 8. `on_gpu_work()` is called each frame per [`FrameStage`] for the flow's own GPU work
///    (compute, passes that read the depth buffer or the last frame)
///
pub trait GraphicsFlow<S, E: Send> {
    /// Async preparation before `on_init`; must yield to keep the loader animating.
    fn on_init_async(&mut self, _ctx: InitContext) -> futures::future::LocalBoxFuture<'_, ()> {
        Box::pin(std::future::ready(()))
    }

    /// Initialize the flow and configure the context.
    ///
    /// This is the only place to modify the Context and configure things such as the default
    /// background colour or camera start position.
    fn on_init(&mut self, _ctx: &mut Context, _state: &mut S) -> Out<S, E> {
        Out::Empty
    }

    /// Receive assets or errors once per request.
    /// Singles receive `None`; batches receive `Some(event)`.
    fn on_load(
        &mut self,
        _ctx: &Context,
        _state: &mut S,
        _event: Option<E>,
        result: Result<Vec<Asset>, Vec<LoadErr>>,
    ) -> Out<S, E> {
        if let Err(errors) = result {
            for error in errors {
                log::error!("{error}");
            }
        }
        Out::Empty
    }

    /// Handle a click on an object rendered by this flow.
    ///
    ///
    /// `on_click` is triggered when something on the screen (rendered by `self`) was clicked on.
    ///
    /// `id` is the ID that correlates to a specific mesh set via `on_render`.
    /// It is advised to use a unique u32 id for each element that should be selectable
    ///
    /// When the render type `Custom` is used then also picking has to be implemented by the caller.
    /// See `flow_ngin::pick::draw_to_pick_buffer` for more information about custom picking.
    ////
    /// picking; see [`crate::pick::draw_to_pick_buffer`] for details.
    fn on_click(&mut self, _ctx: &Context, _state: &mut S, _id: PickId) -> Out<S, E> {
        Out::Empty
    }

    /// Update state every frame.
    ///
    /// Called every frame with the elapsed time `dt`. Use for animations,
    /// physics updates, and other per-frame logic.
    fn on_update(&mut self, _ctx: &Context, _state: &mut S, _dt: Duration) -> Out<S, E> {
        Out::Empty
    }

    /// Update state periodically.
    ///
    /// Called every `tick_duration_millis` milliseconds (configurable via context).
    /// Use for discrete game logic that doesn't need to run every frame.
    fn on_tick(&mut self, _ctx: &Context, _state: &mut S) -> Out<S, E> {
        Out::Empty
    }

    /// Handle raw device events (keyboard, mouse hardware input).
    fn on_device_events(
        &mut self,
        _ctx: &Context,
        _state: &mut S,
        _event: &DeviceEvent,
    ) -> Out<S, E> {
        Out::Empty
    }

    /// Handle window events (keyboard, mouse, window resizing, etc.).
    fn on_window_events(
        &mut self,
        _ctx: &Context,
        _state: &mut S,
        _event: &WindowEvent,
    ) -> Out<S, E> {
        Out::Empty
    }

    /// Handle custom application events.
    ///
    /// Return `Out::Forward(event)` (also inside `Out::Composed`) to signal it was not consumed.
    fn on_custom_events(&mut self, _ctx: &Context, _state: &mut S, event: E) -> Out<S, E> {
        Out::Forward(event)
    }

    /// Optional light projection for worlds with a floating origin. The first
    /// override is shared by every caster and receiver in this frame.
    fn shadow_projection(&self) -> Option<cgmath::Matrix4<f32>> {
        None
    }

    /// Append custom depth draws after standard geometry. The pass is single-sampled
    /// with shadow::FORMAT and no color targets. Do not sample its depth attachment.
    fn on_shadow_render(
        &self,
        _ctx: &Context,
        _projection: cgmath::Matrix4<f32>,
        _pass: &mut wgpu::RenderPass<'_>,
    ) {
    }

    /// Finish work that depends on the completed map before camera draws.
    /// Also called when disabled so flows can finish preparing camera lists.
    fn after_shadows(&self, _ctx: &Context, _encoder: &mut wgpu::CommandEncoder) {}

    /// Return renderable objects for this flow.
    ///
    /// Called each frame. Collect your objects into a [`Render`] and return it.
    /// The engine will batch and render all flows' renders in optimal order.
    fn on_render<'pass>(&self) -> Render<'_, 'pass> {
        Render::None
    }

    /// The flow's own GPU work at `stage` of this frame: compute passes, or render passes that
    /// read the depth buffer, the scene's colour or the last frame's (see [`crate::frame`]).
    /// Called each frame for every stage, after `on_render`. Most flows have none.
    fn on_gpu_work(&self, _stage: FrameStage) -> Vec<GpuWork<'_>> {
        Vec::new()
    }

    #[cfg(feature = "integration-tests")]
    fn render_to_texture(
        &self,
        _ctx: &Context,
        _state: &mut S,
        _texture: &mut image::ImageBuffer<image::Rgba<u8>, wgpu::BufferView>,
    ) -> Result<ImageTestResult, anyhow::Error> {
        Ok(ImageTestResult::Passed)
    }
}

// Dummy impl to make wasm work
impl<State, Event> Debug for dyn GraphicsFlow<State, Event> + 'static {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GraphicsFlow")
    }
}

/// Type alias for a flow constructor (factory function).
///
/// A flow constructor takes an `InitContext` and asynchronously returns a
/// boxed `GraphicsFlow`. This allows lazy initialization and resource loading.
pub type FlowConstructor<S, E> =
    Box<dyn FnOnce(InitContext) -> Pin<Box<dyn Future<Output = Box<dyn GraphicsFlow<S, E>>>>>>;

/// Application state bundle: GPU context, app state, and surface status.
#[derive(Debug)]
pub struct AppState<State: 'static> {
    pub(crate) ctx: Context,
    state: State,
    is_surface_configured: bool,
    /// The test render's depth texture, kept across frames like the screen's, so the frame
    /// stages read the last frame's depth in tests too (`crate::frame`).
    #[cfg(feature = "integration-tests")]
    test_depth: Option<wgpu::Texture>,
}
impl<'a, State: Default> AppState<State> {
    async fn new(window: Arc<Window>, run_config: RunConfig) -> Self {
        let ctx = Context::new(window, &run_config).await;
        let ctx = match ctx {
            Ok(ctx) => ctx,
            Err(e) => panic!(
                "App initialization failed. Cannot create the main context: {}",
                e
            ),
        };
        let state = State::default();
        let is_surface_configured = false;
        Self {
            ctx,
            state,
            is_surface_configured,
            #[cfg(feature = "integration-tests")]
            test_depth: None,
        }
    }

    fn resize(&mut self, width: u32, height: u32) {
        if width > 0 && height > 0 {
            self.ctx.resize_surface(width, height);
            self.is_surface_configured = true;
        }
    }

    fn get_surface_texture(&self) -> Option<wgpu::SurfaceTexture> {
        match self.ctx.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(tex)
            | wgpu::CurrentSurfaceTexture::Suboptimal(tex) => Some(tex),
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => None,
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                let size = self.ctx.window.inner_size();
                log::warn!(
                    "Surface lost/outdated, needs reconfigure ({}x{})",
                    size.width,
                    size.height
                );
                None
            }
            wgpu::CurrentSurfaceTexture::Validation => {
                log::error!("Surface validation error");
                None
            }
        }
    }

    #[cfg(feature = "integration-tests")]
    fn get_test_texture(&self, extent3d: wgpu::Extent3d) -> wgpu::Texture {
        self.ctx.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("Golden Image Test Output Texture"),
            size: extent3d,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.ctx.config.format.add_srgb_suffix(),
            usage: wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        })
    }

    /// Size and sample count of last frame.
    #[cfg(feature = "integration-tests")]
    fn get_test_depth_texture(
        &mut self,
        extent3d: wgpu::Extent3d,
        sample_count: u32,
    ) -> wgpu::Texture {
        if let Some(depth) = self
            .test_depth
            .as_ref()
            .filter(|d| d.size() == extent3d && d.sample_count() == sample_count)
        {
            return depth.clone();
        }
        let depth = self.ctx.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("Pick depth texture"),
            size: extent3d,
            mip_level_count: 1,
            sample_count,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Depth32Float,
            // Readable in the frame stages, like the screen's (`crate::frame`).
            usage: if sample_count > 1 {
                if self.ctx.frame.ms_depth_readable {
                    wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING
                } else {
                    wgpu::TextureUsages::RENDER_ATTACHMENT
                }
            } else {
                wgpu::TextureUsages::COPY_SRC
                    | wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING
            },
            view_formats: &[],
        });
        self.test_depth = Some(depth.clone());
        depth
    }

    #[cfg(feature = "integration-tests")]
    fn get_with_height(&self) -> (u32, u32) {
        // The img lib requires divisibility of 256...
        let width = self.ctx.config.width;
        let height = self.ctx.config.height;
        let width_offset = 256 - (width % 256);
        let height_offset = 256 - (height % 256);
        let width = width + width_offset;
        let height = height + height_offset;
        (width, height)
    }

    #[cfg(feature = "integration-tests")]
    fn get_test_3d_extent(&self) -> wgpu::Extent3d {
        let (width, height) = self.get_with_height();
        wgpu::Extent3d {
            width: width,
            height: height,
            depth_or_array_layers: 1,
        }
    }

    fn render<Event: Send>(
        &'a mut self,
        graphics_flows: &mut Vec<Box<dyn GraphicsFlow<State, Event>>>,
        #[cfg(feature = "integration-tests")] async_runtime: &Runtime,
        #[cfg(feature = "integration-tests")] event_loop: &winit::event_loop::EventLoopProxy<
            FlowEvent<State, Event>,
        >,
    ) -> Result<(), anyhow::Error> {
        // invoke main render loop
        self.ctx.window.request_redraw();

        // Rendering requires the surface to be configured
        if !self.is_surface_configured {
            return Ok(());
        }

        let output = match self.get_surface_texture() {
            Some(tex) => tex,
            None => return Ok(()),
        };
        // Include changes from light callbacks, on_init, and Out::Configure.
        self.ctx.queue.write_buffer(
            &self.ctx.light.buffer,
            0,
            bytemuck::bytes_of(&self.ctx.light.uniform),
        );
        // TODO: different view for golden img testing
        #[cfg(not(feature = "integration-tests"))]
        let view = output.texture.create_view(&wgpu::TextureViewDescriptor {
            format: Some(self.ctx.config.format.add_srgb_suffix()),
            ..Default::default()
        });

        #[cfg(feature = "integration-tests")]
        let (tex, msaa_tex, depth) = {
            let extent3d = self.get_test_3d_extent();
            let sample_count = self.ctx.anti_aliasing.sample_count();
            let tex = self.get_test_texture(extent3d.clone());
            let msaa_tex = if sample_count > 1 {
                Some(self.ctx.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("Test MSAA Color Texture"),
                    size: extent3d.clone(),
                    mip_level_count: 1,
                    sample_count,
                    dimension: wgpu::TextureDimension::D2,
                    format: self.ctx.config.format.add_srgb_suffix(),
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                    view_formats: &[],
                }))
            } else {
                None
            };
            let depth = self.get_test_depth_texture(extent3d, sample_count);
            (tex, msaa_tex, depth)
        };

        // Pre-create views so they live long enough for the render pass
        #[cfg(feature = "integration-tests")]
        let tex_view = tex.create_view(&wgpu::TextureViewDescriptor::default());
        #[cfg(feature = "integration-tests")]
        let msaa_tex_view = msaa_tex
            .as_ref()
            .map(|t| t.create_view(&wgpu::TextureViewDescriptor::default()));
        #[cfg(feature = "integration-tests")]
        let depth_view = depth.create_view(&wgpu::TextureViewDescriptor::default());

        // A flow may have moved the camera after its uniform was written (`Out::Configure` in
        // `on_update`). Write it again, so the scene is drawn with the camera of this frame.
        self.ctx
            .camera
            .uniform
            .update_view_proj(&self.ctx.camera.camera, &self.ctx.projection);
        let view_proj = self.ctx.render_projection() * self.ctx.camera.camera.calc_matrix();
        self.ctx.camera.uniform.view_proj = view_proj.into();
        self.ctx.queue.write_buffer(
            &self.ctx.camera.buffer,
            0,
            bytemuck::cast_slice(&[self.ctx.camera.uniform]),
        );

        // The frame is recorded in this block, so the flows' borrowed work and renders end
        // with it.
        let mut wrote_lighting = false;
        let encoder = {
            // The flows' own GPU work, per stage (`crate::frame`).
            let mut work: [Vec<GpuWork<'_>>; 3] = Default::default();
            for flow in graphics_flows.iter() {
                for (i, stage) in FrameStage::ALL.into_iter().enumerate() {
                    work[i].extend(flow.on_gpu_work(stage));
                }
            }
            let any_work = work.iter().any(|w| !w.is_empty());
            let split_after_opaque = !work[1].is_empty();

            #[cfg(not(feature = "integration-tests"))]
            let frame_size = [self.ctx.config.width, self.ctx.config.height];
            #[cfg(feature = "integration-tests")]
            let frame_size = {
                let (width, height) = self.get_with_height();
                [width, height]
            };
            let sample_count = self.ctx.anti_aliasing.sample_count();
            let color_format = self.ctx.config.format.add_srgb_suffix();
            // Make what this frame needs before borrowing the context for drawing.
            let device = self.ctx.device.clone();
            let lighting = self.ctx.lighting_enabled();
            self.ctx.frame.prepare_lighting(&device, frame_size, lighting);
            let scene_targets = self.ctx.frame.scene_targets;
            let taa = self.ctx.anti_aliasing.taa();
            if scene_targets.is_some() || taa.is_some() {
                self.ctx
                    .frame
                    .scene_textures(&device, frame_size, color_format);
                self.ctx.frame.blit(&device, color_format);
            } else {
                self.ctx.frame.scene = None;
                self.ctx.frame.previous_valid = false;
            }
            if taa.is_some() {
                self.ctx.frame.temporal.get_or_insert_with(|| {
                    crate::temporal::Temporal::new(&device, frame_size, color_format)
                });
            } else {
                self.ctx.frame.temporal = None;
            }
            let resolve_depth = any_work && sample_count > 1 && self.ctx.frame.ms_depth_readable;
            if resolve_depth {
                self.ctx.frame.resolved_depth(&device, frame_size);
                self.ctx.frame.depth_resolve(&device);
            }

            let ctx = &self.ctx;
            let frame = &ctx.frame;
            #[cfg(not(feature = "integration-tests"))]
            let (final_view, msaa_view, depth_view) =
                (&view, ctx.msaa_view.as_ref(), &ctx.depth_texture.view);
            #[cfg(feature = "integration-tests")]
            let (final_view, msaa_view, depth_view) =
                (&tex_view, msaa_tex_view.as_ref(), &depth_view);
            // The scene resolves into the scene texture when scene targets are on, else the screen.
            let scene_view = frame.scene.as_ref().map(|scene| &scene[frame.current].view);
            let previous_color = frame
                .scene
                .as_ref()
                .filter(|_| scene_targets.is_some_and(|t| t.previous_color) && frame.previous_valid)
                .map(|scene| &scene[1 - frame.current].view);
            let output = scene_view.unwrap_or(final_view);
            let main_target = frame.temporal.as_ref().map_or(output, |t| &t.raw);
            let (color_attachment, color_resolve) = match msaa_view {
                Some(msaa) => (msaa, Some(main_target)),
                None => (main_target, None),
            };
            let readable_depth = if sample_count == 1 {
                Some(depth_view)
            } else {
                frame
                    .resolved_depth
                    .as_ref()
                    .filter(|_| frame.ms_depth_readable)
                    .map(|t| &t.view)
            };
            let (view_proj, previous_view_proj, inverse_view_proj) = frame.matrices(view_proj);
            let targets = |stage: FrameStage| FrameTargets {
                stage,
                size: frame_size,
                sample_count,
                frame_index: frame.frame_index,
                view_proj,
                previous_view_proj,
                inverse_view_proj,
                depth: readable_depth,
                depth_attachment: depth_view,
                color_attachment: if stage == FrameStage::AfterScene && frame.temporal.is_some() {
                    output
                } else {
                    color_attachment
                },
                color_resolve,
                color_format,
                color: match stage {
                    FrameStage::BeforeScene => None,
                    FrameStage::AfterOpaque => scene_view.map(|_| main_target),
                    FrameStage::AfterScene => scene_view,
                },
                previous_color,
                previous_lighting: frame.lighting.as_ref().filter(|_| {
                    stage == FrameStage::BeforeScene && frame.lighting_view.is_some()
                }),
                lighting: frame.lighting.as_ref().filter(|_| stage == FrameStage::AfterOpaque),
            };
            let resolve = |encoder: &mut wgpu::CommandEncoder| {
                if let (true, Some(pipeline), Some(resolved)) = (
                    resolve_depth,
                    frame.depth_resolve.as_ref(),
                    frame.resolved_depth.as_ref(),
                ) {
                    crate::frame::fullscreen_pass(
                        &ctx.device,
                        encoder,
                        pipeline,
                        depth_view,
                        None,
                        Some(&resolved.view),
                    );
                }
            };
            let main_pass = |encoder: &mut wgpu::CommandEncoder, load: bool, overlay: bool,
                             light_load: Option<wgpu::LoadOp<wgpu::Color>>| {
                encoder
                    .begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("Render Pass"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: if overlay { output } else { color_attachment },
                            resolve_target: color_resolve,
                            ops: wgpu::Operations {
                                load: if load {
                                    wgpu::LoadOp::Load
                                } else {
                                    wgpu::LoadOp::Clear(ctx.clear_colour)
                                },
                                store: wgpu::StoreOp::Store,
                            },
                            depth_slice: None,
                        }), light_load.map(|load| wgpu::RenderPassColorAttachment {
                            view: frame.lighting.as_ref().expect("lighting requested"),
                            resolve_target: None,
                            ops: wgpu::Operations { load, store: wgpu::StoreOp::Store },
                            depth_slice: None,
                        })][..if light_load.is_some() { 2 } else { 1 }],
                        depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                            view: depth_view,
                            depth_ops: Some(wgpu::Operations {
                                load: if load {
                                    wgpu::LoadOp::Load
                                } else {
                                    wgpu::LoadOp::Clear(1.0)
                                },
                                store: wgpu::StoreOp::Store,
                            }),
                            stencil_ops: None,
                        }),
                        occlusion_query_set: None,
                        timestamp_writes: None,
                        ..Default::default()
                    })
                    .forget_lifetime()
            };

            let mut encoder: wgpu::CommandEncoder =
                ctx.device
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                        label: Some("Render Encoder"),
                    });
            let [before_scene, after_opaque, after_scene] = work;
            if !before_scene.is_empty() {
                let targets = targets(FrameStage::BeforeScene);
                for work in before_scene {
                    work(ctx, &targets, &mut encoder);
                }
            }
            {
                let mut basics: Vec<Instanced> = Vec::new();
                let mut trans: Vec<(Instanced, TransparencyUniform)> = Vec::new();
                let mut guis: Vec<Flat> = Vec::new();
                let mut terrain: Vec<Geometry> = Vec::new();
                let mut opaque_customs = Vec::new();
                let mut customs = Vec::new();
                graphics_flows.iter().for_each(|flow| {
                    let render = flow.on_render();
                    render.collect_batches(
                        &mut basics,
                        &mut trans,
                        &mut guis,
                        &mut terrain,
                        &mut opaque_customs,
                        &mut customs,
                    );
                });

                // Reuse the batches for both views. Custom draws are FnOnce and stay
                // in the camera pass unless a flow supplies its own shadow hook.
                let lighting_group = if let Some(map) = ctx.shadow_map() {
                    let projection = graphics_flows
                        .iter()
                        .find_map(|flow| flow.shadow_projection())
                        .unwrap_or_else(|| {
                            map.config.camera_projection(
                                ctx.sun,
                                &ctx.camera.camera,
                                [0.; 3].into(),
                            )
                        });
                    let sun = crate::shadow::Uniform::new(projection, ctx.sun, map.config);
                    ctx.queue
                        .write_buffer(&map.uniform, 0, bytemuck::bytes_of(&sun));
                    map.record(&mut encoder, |pass| {
                        for draw in &basics {
                            map.draw_model(pass, draw);
                        }
                        for draw in &terrain {
                            map.draw_terrain(pass, draw);
                        }
                        if map.config.transparent_casters {
                            for (draw, tint) in &trans {
                                if tint.alpha > 0. {
                                    map.draw_model(pass, draw);
                                }
                            }
                        }
                        for flow in graphics_flows.iter() {
                            flow.on_shadow_render(ctx, projection, pass);
                        }
                    });
                    &map.lighting
                } else {
                    &ctx.light.bind_group
                };
                for flow in graphics_flows.iter() {
                    flow.after_shadows(ctx, &mut encoder);
                }

                let mut render_pass: wgpu::RenderPass<'_> =
                    main_pass(&mut encoder, false, false, None);

                // Actual rendering:
                if ctx.light.model.is_some() {
                    render_pass.set_pipeline(&ctx.pipelines.light);
                    render_pass.draw_light_model(
                        ctx.light.model.as_ref().unwrap(),
                        &ctx.camera.bind_group,
                        lighting_group,
                    );
                }
                for instanced in basics {
                    if instanced.amount == 0 {
                        log::debug!("you attemted to render instances, nothing drawn to screen.");
                        continue;
                    }
                    let Some(amount) = instanced.checked_amount("opaque") else {
                        continue;
                    };
                    let pipelines = &ctx.pipelines;
                    render_pass.set_pipeline(match (instanced.front_face, instanced.tiled) {
                        (wgpu::FrontFace::Cw, false) => &pipelines.basic_cw,
                        (wgpu::FrontFace::Cw, true) => &pipelines.basic_tiled_cw,
                        (wgpu::FrontFace::Ccw, false) => &pipelines.basic,
                        (wgpu::FrontFace::Ccw, true) => &pipelines.basic_tiled,
                    });
                    render_pass.set_vertex_buffer(1, instanced.instance.slice(..));
                    render_pass.draw_model_instanced(
                        &instanced.model,
                        0..amount,
                        &ctx.camera.bind_group,
                        lighting_group,
                    );
                }

                render_pass.set_pipeline(&ctx.pipelines.terrain);
                for button in terrain {
                    render_pass.set_vertex_buffer(1, button.instance.slice(..));
                    render_pass.set_bind_group(0, button.group, &[]);
                    render_pass.set_bind_group(1, &ctx.camera.bind_group, &[]);
                    render_pass.set_bind_group(2, lighting_group, &[]);
                    render_pass.set_vertex_buffer(0, button.vertex.slice(..));
                    render_pass.set_index_buffer(button.index.slice(..), wgpu::IndexFormat::Uint16);
                    render_pass.draw_indexed(0..button.amount as u32, 0, 0..1);
                }

                // Custom draws that belong to the opaque phase (they write depth), so the
                // transparent objects below blend over them.
                // Preserve flow order. Only pipelines opting in have a second attachment.
                let mut lit_pass = false;
                for (lit, custom) in opaque_customs {
                    let lit = lit && lighting;
                    if lit != lit_pass {
                        drop(render_pass);
                        let load = lit.then_some(if wrote_lighting {
                            wgpu::LoadOp::Load
                        } else {
                            wgpu::LoadOp::Clear(wgpu::Color::BLACK)
                        });
                        render_pass = main_pass(&mut encoder, true, false, load);
                        lit_pass = lit;
                        wrote_lighting |= lit;
                    }
                    custom(ctx, &mut render_pass);
                }

                // Work after the opaque phase runs between two halves of the main pass.
                if split_after_opaque || lit_pass {
                    drop(render_pass);
                    resolve(&mut encoder);
                    let targets = targets(FrameStage::AfterOpaque);
                    for work in after_opaque {
                        work(ctx, &targets, &mut encoder);
                    }
                    render_pass = main_pass(&mut encoder, true, false, None);
                }

                render_pass.set_pipeline(&ctx.pipelines.transparent);
                let transparency_layout = mk_transparency_bind_group_layout(&ctx.device);
                for (instanced, transparency) in trans {
                    if instanced.amount == 0 {
                        log::debug!("you attemted to render instances, nothing drawn to screen.");
                        continue;
                    }
                    let Some(amount) = instanced.checked_amount("transparent") else {
                        continue;
                    };
                    let transparency_buffer =
                        ctx.device
                            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                                label: Some("Transparency Buffer"),
                                contents: bytemuck::bytes_of(&transparency),
                                usage: wgpu::BufferUsages::UNIFORM,
                            });
                    let transparency_bind_group = mk_transparency_bind_group(
                        &ctx.device,
                        &transparency_buffer,
                        &transparency_layout,
                    );
                    render_pass.set_bind_group(3, &transparency_bind_group, &[]);
                    render_pass.set_vertex_buffer(1, instanced.instance.slice(..));
                    render_pass.draw_model_instanced(
                        &instanced.model,
                        0..amount,
                        &ctx.camera.bind_group,
                        lighting_group,
                    );
                }

                if let (Some(temporal), Some(config)) = (&frame.temporal, taa) {
                    drop(render_pass);
                    temporal.resolve(ctx, &mut encoder, depth_view, output, view_proj, config);
                    render_pass = main_pass(&mut encoder, true, true, None);
                }
                render_pass.set_pipeline(&ctx.pipelines.gui);
                render_pass.set_bind_group(1, &ctx.screen_size.bind_group, &[]);
                for flat in &guis {
                    crate::render::draw_flat(&mut render_pass, flat);
                }

                for custom in customs {
                    custom(ctx, &mut render_pass);
                }
            }
            // The depth of the whole scene, for `AfterScene` and for the next frame's
            // `BeforeScene` (with anti-aliasing; a no-op otherwise).
            resolve(&mut encoder);
            if !after_scene.is_empty() {
                let targets = targets(FrameStage::AfterScene);
                for work in after_scene {
                    work(ctx, &targets, &mut encoder);
                }
            }
            // With scene targets, the scene was drawn into an engine texture: copy it to the screen.
            if let (Some(scene_view), Some(blit)) = (scene_view, frame.blit.as_ref()) {
                crate::frame::fullscreen_pass(
                    &ctx.device,
                    &mut encoder,
                    blit,
                    scene_view,
                    Some(final_view),
                    None,
                );
            }
            encoder
        };
        self.ctx.frame.lighting_view = wrote_lighting.then_some(view_proj);
        self.ctx.frame.finish(view_proj);
        #[cfg(feature = "integration-tests")]
        let mut encoder = encoder;

        #[cfg(feature = "integration-tests")]
        let output_buffer = {
            let u32_size = std::mem::size_of::<u32>() as u32;
            let (width, height) = self.get_with_height();
            let output_buffer_size = (u32_size * (width) * (height)) as wgpu::BufferAddress;
            let output_buffer_desc = wgpu::BufferDescriptor {
                size: output_buffer_size,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                label: None,
                mapped_at_creation: false,
            };
            let output_buffer = self.ctx.device.create_buffer(&output_buffer_desc);
            encoder.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    aspect: wgpu::TextureAspect::All,
                    texture: &tex,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &output_buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(u32_size * (width)),
                        rows_per_image: Some(height),
                    },
                },
                self.get_test_3d_extent(),
            );
            output_buffer
        };

        self.ctx.queue.submit(iter::once(encoder.finish()));

        #[cfg(feature = "integration-tests")]
        let fut_img = async {
            let (tx, rx) = futures_intrusive::channel::shared::oneshot_channel();
            let buffer_slice = output_buffer.slice(..);
            buffer_slice.map_async(wgpu::MapMode::Read, move |result| {
                tx.send(result).unwrap();
            });
            self.ctx
                .device
                .poll(wgpu::PollType::Wait {
                    submission_index: None,
                    timeout: Some(Duration::from_secs(3)),
                })
                .unwrap();
            rx.receive().await.unwrap().unwrap();
            let data = buffer_slice
                .get_mapped_range()
                .expect("GPU readback buffer must be mapped");
            let (width, height) = self.get_with_height();
            let buffer =
                image::ImageBuffer::<image::Rgba<u8>, _>::from_raw(width, height, data).unwrap();
            buffer
        };
        #[cfg(feature = "integration-tests")]
        {
            use std::convert::identity;

            let mut img: image::ImageBuffer<image::Rgba<u8>, wgpu::BufferView> =
                async_runtime.block_on(fut_img);
            let state = &mut self.state;
            let all_passed = graphics_flows
                .iter_mut()
                .map(|flow| flow.render_to_texture(&self.ctx, state, &mut img))
                .map(|res| match res {
                    Err(e) => panic!("{}", e),
                    Ok(ImageTestResult::Passed) => true,
                    Ok(ImageTestResult::Failed) => panic!("Assertion failed"),
                    Ok(ImageTestResult::Waiting) => false,
                })
                .all(identity);
            if all_passed {
                event_loop
                    .send_event(FlowEvent::Exit)
                    .expect("All assertions passed but the winit event-loop could not safely exit")
            }
        }

        self.ctx.queue.present(output);
        Ok(())
    }
}

pub struct App<State: 'static, Event: 'static> {
    #[cfg(not(target_arch = "wasm32"))]
    async_runtime: tokio::runtime::Runtime,
    #[cfg(not(target_arch = "wasm32"))]
    local_tasks: Option<tokio::task::LocalSet>,
    proxy: winit::event_loop::EventLoopProxy<FlowEvent<State, Event>>,
    state: Option<AppState<State>>,
    // This will hold the fully initialized flows once they are ready.
    graphics_flows: Vec<Box<dyn GraphicsFlow<State, Event>>>,
    // This holds the constructors at the star.
    // We use Option to `take()` it after use.
    constructors: Option<Vec<FlowConstructor<State, Event>>>,
    /// How the device is made (`run_with`).
    run_config: RunConfig,
    startup: Option<Startup<State, Event>>,
    last_time: Instant,
    time_since_tick: Duration,
}

impl<'a, State, Event> App<State, Event>
where
    State: 'static,
    Event: 'static,
{
    fn new(
        event_loop: &EventLoop<FlowEvent<State, Event>>,
        constructors: Vec<FlowConstructor<State, Event>>,
        run_config: RunConfig,
    ) -> Self {
        let proxy = event_loop.create_proxy();
        #[cfg(not(target_arch = "wasm32"))]
        let async_runtime = tokio::runtime::Runtime::new().unwrap();
        Self {
            #[cfg(not(target_arch = "wasm32"))]
            async_runtime,
            #[cfg(not(target_arch = "wasm32"))]
            local_tasks: None,
            proxy,
            state: None,
            graphics_flows: Vec::new(),
            constructors: Some(constructors),
            run_config,
            startup: None,
            last_time: Instant::now(),
            time_since_tick: Duration::from_millis(0),
        }
    }
}

pub(crate) enum FlowEvent<State: 'static, Event: 'static> {
    #[cfg(not(target_arch = "wasm32"))]
    WakeTasks,
    StartupReady,
    #[cfg(target_arch = "wasm32")]
    Initialized {
        state: AppState<State>,
    },
    #[allow(dead_code)]
    Id((u32, HashSet<usize>)),
    #[allow(dead_code)]
    #[cfg(not(target_arch = "wasm32"))]
    Mut(Box<dyn FnOnce(&mut State) + Send>),
    #[cfg(target_arch = "wasm32")]
    Mut(Box<dyn FnOnce(&mut State)>),
    #[allow(dead_code)]
    Custom(Event),
    Loaded {
        recipient: usize,
        event: Option<Event>,
        result: Result<Vec<Asset>, Vec<LoadErr>>,
    },
    /// A file requested by `ctx.audio.play`/`preload` was loaded (`None` on failure).
    #[cfg(feature = "audio")]
    SoundLoaded {
        path: String,
        sound: Option<crate::audio::Sound>,
    },
    #[allow(dead_code)]
    Exit,
}
impl<State, Event> Debug for FlowEvent<State, Event> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::WakeTasks => f.write_str("WakeTasks"),
            Self::StartupReady => f.write_str("StartupReady"),
            #[cfg(target_arch = "wasm32")]
            Self::Initialized { .. } => f.write_str("Initialized"),
            Self::Id(arg0) => f.debug_tuple("Id").field(arg0).finish(),
            Self::Mut(_) => f.write_str("Mut(|&mut State| -> {...})"),
            Self::Loaded { recipient, .. } => f
                .debug_struct("Loaded")
                .field("recipient", recipient)
                .finish(),
            #[cfg(feature = "audio")]
            Self::SoundLoaded { path, .. } => {
                f.debug_struct("SoundLoaded").field("path", path).finish()
            }
            Self::Custom(_) => f.write_str("Custom(E)"),
            Self::Exit => f.write_str("Exit"),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
struct TaskWake<S: 'static, E: 'static>(winit::event_loop::EventLoopProxy<FlowEvent<S, E>>);

#[cfg(not(target_arch = "wasm32"))]
impl<S: 'static, E: Send + 'static> std::task::Wake for TaskWake<S, E> {
    fn wake(self: Arc<Self>) {
        let _ = self.0.send_event(FlowEvent::WakeTasks);
    }
}

impl<State: Default + 'static, Event: Send + 'static> App<State, Event> {
    fn start_loading(&mut self, mut state: AppState<State>) {
        let constructors = self.constructors.take().unwrap_or_default();
        let (startup, task) = Startup::new(&state.ctx, constructors, self.proxy.clone());
        self.startup = Some(startup);
        #[cfg(not(target_arch = "wasm32"))]
        {
            let local_tasks = tokio::task::LocalSet::new();
            local_tasks.spawn_local(task);
            self.local_tasks = Some(local_tasks);
            let _ = self.proxy.send_event(FlowEvent::WakeTasks);
        }
        #[cfg(target_arch = "wasm32")]
        wasm_bindgen_futures::spawn_local(task);
        let size = state.ctx.window.inner_size();
        state.resize(size.width, size.height);
        state.ctx.window.request_redraw();
        self.state = Some(state);
        self.last_time = Instant::now();
        self.time_since_tick = Duration::ZERO;
    }

    fn finish_loading(&mut self) {
        let Some(mut startup) = self.startup.take() else {
            return;
        };
        self.graphics_flows = startup
            .ready
            .try_recv()
            .expect("Startup task completed")
            .expect("StartupReady requires prepared flows")
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        #[cfg(not(target_arch = "wasm32"))]
        drop(self.local_tasks.take());
        let state = self.state.as_mut().expect("Loading requires a GPU context");
        for (flow_id, flow) in self.graphics_flows.iter_mut().enumerate() {
            let out = flow.on_init(&mut state.ctx, &mut state.state);
            handle_flow_output(
                #[cfg(not(target_arch = "wasm32"))]
                &self.async_runtime,
                &mut state.state,
                &mut state.ctx,
                self.proxy.clone(),
                flow_id,
                out,
            );
        }
        for event in startup.events {
            let _ = self.proxy.send_event(event);
        }
        self.last_time = Instant::now();
        self.time_since_tick = Duration::ZERO;
        state.ctx.window.request_redraw();
    }
}

impl<State: 'static + Default, Event: Send + 'static> ApplicationHandler<FlowEvent<State, Event>>
    for App<State, Event>
{
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.state.is_some() {
            return;
        }
        #[allow(unused_mut)]
        let mut window_attributes = Window::default_attributes();

        #[cfg(target_arch = "wasm32")]
        {
            use wasm_bindgen::JsCast;
            use winit::platform::web::WindowAttributesExtWebSys;

            const CANVAS_ID: &str = "canvas";

            let window = wgpu::web_sys::window().unwrap_throw();
            let document = window.document().unwrap_throw();
            let canvas = document.get_element_by_id(CANVAS_ID).unwrap_throw();
            let html_canvas_element = canvas.unchecked_into();
            window_attributes = window_attributes.with_canvas(Some(html_canvas_element));
        }

        let window = Arc::new(event_loop.create_window(window_attributes).unwrap());

        #[cfg(not(target_arch = "wasm32"))]
        {
            let state = self
                .async_runtime
                .block_on(AppState::new(window, self.run_config.clone()));
            self.start_loading(state);
        }

        #[cfg(target_arch = "wasm32")]
        {
            let proxy = self.proxy.clone();
            let run_config = self.run_config.clone();
            wasm_bindgen_futures::spawn_local(async move {
                let state = AppState::new(window, run_config).await;
                let _ = proxy.send_event(FlowEvent::Initialized { state });
            });
        }
    }

    #[allow(unused_mut)]
    fn user_event(&mut self, event_loop: &ActiveEventLoop, mut event: FlowEvent<State, Event>) {
        #[cfg(not(target_arch = "wasm32"))]
        if matches!(event, FlowEvent::WakeTasks) {
            let Some(local_tasks) = self.local_tasks.as_mut() else {
                return;
            };
            let _runtime = self.async_runtime.enter();
            let waker = std::task::Waker::from(Arc::new(TaskWake(self.proxy.clone())));
            let _ = std::future::Future::poll(
                Pin::new(local_tasks),
                &mut std::task::Context::from_waker(&waker),
            );
            return;
        }
        if let Some(startup) = &mut self.startup {
            if !matches!(event, FlowEvent::Exit | FlowEvent::StartupReady) {
                startup.events.push(event);
                return;
            }
        }
        match event {
            #[cfg(not(target_arch = "wasm32"))]
            FlowEvent::WakeTasks => unreachable!(),
            FlowEvent::StartupReady => self.finish_loading(),
            #[cfg(target_arch = "wasm32")]
            FlowEvent::Initialized { state } => self.start_loading(state),
            FlowEvent::Id((pick_id, flow_ids)) => {
                if let Some(state) = &mut self.state {
                    state.ctx.mouse.toggle(PickId(pick_id));
                    flow_ids.into_iter().for_each(|flow_id| {
                        if let Some(flow) = self.graphics_flows.get_mut(flow_id) {
                            let out = flow.on_click(&state.ctx, &mut state.state, PickId(pick_id));
                            handle_flow_output(
                                #[cfg(not(target_arch = "wasm32"))]
                                &self.async_runtime,
                                &mut state.state,
                                &mut state.ctx,
                                self.proxy.clone(),
                                flow_id,
                                out,
                            );
                        }
                    });
                }
            }
            FlowEvent::Loaded {
                recipient,
                event,
                result,
            } => {
                if let Some(state) = &mut self.state {
                    #[cfg(feature = "audio")]
                    if let Ok(assets) = &result {
                        for asset in assets {
                            if let crate::resources::AssetSource::Sound(sound) = &asset.source {
                                state.ctx.audio.insert_cached(&asset.path, sound);
                            }
                        }
                    }
                    if let Some(flow) = self.graphics_flows.get_mut(recipient) {
                        let out = flow.on_load(&state.ctx, &mut state.state, event, result);
                        handle_flow_output(
                            #[cfg(not(target_arch = "wasm32"))]
                            &self.async_runtime,
                            &mut state.state,
                            &mut state.ctx,
                            self.proxy.clone(),
                            recipient,
                            out,
                        );
                    }
                }
            }
            #[cfg(feature = "audio")]
            FlowEvent::SoundLoaded { path, sound } => {
                if let Some(state) = &mut self.state {
                    state.ctx.audio.finish_load(&path, sound);
                }
            }
            FlowEvent::Custom(custom_event) => {
                if let Some(state) = &mut self.state {
                    // Each flow sees the events the previous flow forwarded.
                    let mut events = vec![custom_event];
                    for (flow_id, flow) in self.graphics_flows.iter_mut().enumerate() {
                        for event in std::mem::take(&mut events) {
                            let out = flow.on_custom_events(&state.ctx, &mut state.state, event);
                            let out = take_forwarded(out, &mut events);
                            handle_flow_output(
                                #[cfg(not(target_arch = "wasm32"))]
                                &self.async_runtime,
                                &mut state.state,
                                &mut state.ctx,
                                self.proxy.clone(),
                                flow_id,
                                out,
                            );
                        }
                        if events.is_empty() {
                            break;
                        }
                    }
                    if !events.is_empty() {
                        log::warn!("Warning! Custom event was not consumed this cycle");
                    }
                }
            }
            FlowEvent::Mut(fn_once) => {
                if let Some(state) = &mut self.state {
                    fn_once(&mut state.state);
                }
            }
            FlowEvent::Exit => {
                event_loop.exit();
            }
        }
    }

    fn device_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        _device_id: DeviceId,
        event: DeviceEvent,
    ) {
        if self.startup.is_some() {
            return;
        }
        let state = match &mut self.state {
            Some(state) => state,
            None => return,
        };
        if let DeviceEvent::MouseMotion { delta: (dx, dy) } = event {
            let ctx = &mut state.ctx;
            ctx.camera
                .controller
                .handle_mouse_motion(dx, dy, &ctx.mouse.pressed);
            ctx.camera.controller.handle_raw_motion(dx, dy);
        }
        self.graphics_flows
            .iter_mut()
            .enumerate()
            .for_each(|(flow_id, f)| {
                let events = f.on_device_events(&state.ctx, &mut state.state, &event);
                let proxy = self.proxy.clone();
                handle_flow_output(
                    #[cfg(not(target_arch = "wasm32"))]
                    &self.async_runtime,
                    &mut state.state,
                    &mut state.ctx,
                    proxy,
                    flow_id,
                    events,
                );
            });
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: winit::window::WindowId,
        event: WindowEvent,
    ) {
        let state = match &mut self.state {
            Some(state) => state,
            None => return,
        };

        if let Some(startup) = &mut self.startup {
            match event {
                WindowEvent::CloseRequested => event_loop.exit(),
                WindowEvent::Resized(size) => state.resize(size.width, size.height),
                WindowEvent::RedrawRequested => {
                    let dt = self.last_time.elapsed();
                    self.last_time = Instant::now();
                    startup.screen[0].on_update(&state.ctx, &mut state.state, dt);
                    if let Err(error) = state.render(
                        &mut startup.screen,
                        #[cfg(feature = "integration-tests")]
                        &self.async_runtime,
                        #[cfg(feature = "integration-tests")]
                        &self.proxy,
                    ) {
                        log::error!("Unable to render loading screen: {error}");
                    }
                }
                _ => (),
            }
            return;
        }

        // general stuff
        state.ctx.camera.controller.handle_window_events(&event);

        if let WindowEvent::CursorMoved {
            device_id: _,
            position,
        } = event
        {
            let dx = position.x - state.ctx.mouse.coords.x;
            let dy = position.y - state.ctx.mouse.coords.y;
            state.ctx.mouse.prev_coords = state.ctx.mouse.coords;
            state.ctx.mouse.coords = position;
            let ctx = &mut state.ctx;
            ctx.camera
                .controller
                .handle_mouse_motion(dx, dy, &ctx.mouse.pressed);
        };

        // Update config before dispatching so components see current dimensions.
        if let WindowEvent::Resized(size) = event {
            state.resize(size.width, size.height);
        }

        self.graphics_flows
            .iter_mut()
            .enumerate()
            .for_each(|(flow_id, f)| {
                let events = f.on_window_events(&state.ctx, &mut state.state, &event);
                let proxy = self.proxy.clone();
                handle_flow_output(
                    #[cfg(not(target_arch = "wasm32"))]
                    &self.async_runtime,
                    &mut state.state,
                    &mut state.ctx,
                    proxy,
                    flow_id,
                    events,
                );
            });

        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::RedrawRequested => {
                let dt = self.last_time.elapsed();
                self.last_time = Instant::now();
                self.time_since_tick += dt;

                match state.render(
                    &mut self.graphics_flows,
                    #[cfg(feature = "integration-tests")]
                    &self.async_runtime,
                    #[cfg(feature = "integration-tests")]
                    &self.proxy,
                ) {
                    Ok(_) => {
                        if self.time_since_tick
                            >= Duration::from_millis(state.ctx.tick_duration_millis)
                        {
                            self.graphics_flows
                                .iter_mut()
                                .enumerate()
                                .for_each(|(flow_id, f)| {
                                    let events = f.on_tick(&state.ctx, &mut state.state);
                                    let proxy = self.proxy.clone();
                                    handle_flow_output(
                                        #[cfg(not(target_arch = "wasm32"))]
                                        &self.async_runtime,
                                        &mut state.state,
                                        &mut state.ctx,
                                        proxy,
                                        flow_id,
                                        events,
                                    );
                                });
                            self.time_since_tick = Duration::from_millis(0);
                        }
                        // Update the camera
                        state
                            .ctx
                            .camera
                            .controller
                            .update(&mut state.ctx.camera.camera, dt);
                        state
                            .ctx
                            .camera
                            .uniform
                            .update_view_proj(&state.ctx.camera.camera, &state.ctx.projection);
                        // Spatial sounds are heard from the camera unless a fixed listener is set.
                        #[cfg(feature = "audio")]
                        {
                            let camera = &state.ctx.camera.camera;
                            let (position, forward, up) =
                                (camera.position, camera.forward(), camera.up());
                            state.ctx.audio.follow_camera(position, forward, up);
                        }
                        state.ctx.queue.write_buffer(
                            &state.ctx.camera.buffer,
                            0,
                            bytemuck::cast_slice(&[state.ctx.camera.uniform]),
                        );
                        // Update the light
                        state.ctx.light_update.update(
                            &mut state.ctx.light.uniform,
                            &state.ctx.camera.camera,
                            dt,
                        );
                        // Update custom stuff
                        self.graphics_flows
                            .iter_mut()
                            .enumerate()
                            .for_each(|(flow_id, f)| {
                                let events = f.on_update(&state.ctx, &mut state.state, dt);
                                let proxy = self.proxy.clone();
                                handle_flow_output(
                                    #[cfg(not(target_arch = "wasm32"))]
                                    &self.async_runtime,
                                    &mut state.state,
                                    &mut state.ctx,
                                    proxy,
                                    flow_id,
                                    events,
                                );
                            });
                    }
                    Err(e) => {
                        log::error!("Unable to render: {}", e);
                    }
                }
            }
            WindowEvent::MouseInput {
                state: button_state,
                button,
                ..
            } => {
                if let Some(state) = &mut self.state {
                    match (button, button_state.is_pressed()) {
                        (MouseButton::Left, true) => {
                            state.ctx.mouse.pressed = MouseButtonState::Left;
                            if let Some((pick_id, flow_ids)) = draw_to_pick_buffer::<State, Event>(
                                #[cfg(not(target_arch = "wasm32"))]
                                &self.async_runtime,
                                &mut self.graphics_flows,
                                &state.ctx,
                                &state.ctx.mouse,
                                #[cfg(target_arch = "wasm32")]
                                self.proxy.clone(),
                            ) {
                                flow_ids.clone().into_iter().for_each(|flow_id| {
                                    self.graphics_flows.get_mut(flow_id).map(|flow| {
                                        let events = flow.on_click(
                                            &state.ctx,
                                            &mut state.state,
                                            PickId(pick_id),
                                        );
                                        let proxy = self.proxy.clone();
                                        handle_flow_output(
                                            #[cfg(not(target_arch = "wasm32"))]
                                            &self.async_runtime,
                                            &mut state.state,
                                            &mut state.ctx,
                                            proxy,
                                            flow_id,
                                            events,
                                        );
                                    });
                                });
                                state.ctx.mouse.toggle(PickId(pick_id));
                                if flow_ids.len() > 1 && pick_id != PickId::default().0 {
                                    log::warn!(
                                        "Multiple flows (incides {:?}) want to react to the render ID {}.",
                                        flow_ids,
                                        pick_id
                                    );
                                }
                            }
                        }
                        (MouseButton::Right, true) => {
                            state.ctx.mouse.pressed = MouseButtonState::Right;
                        }
                        (_, false) => state.ctx.mouse.pressed = MouseButtonState::None,
                        _ => (),
                    }
                }
            }
            _ => {}
        }
    }
}

fn handle_flow_output<State, Event: Send>(
    #[cfg(not(target_arch = "wasm32"))] async_runtime: &tokio::runtime::Runtime,
    state: &mut State,
    ctx: &mut Context,
    proxy: winit::event_loop::EventLoopProxy<FlowEvent<State, Event>>,
    recipient: usize,
    out: Out<State, Event>,
) {
    match out {
        // Send the events passed by the user to winit
        Out::FutEvent(futures) => {
            let fut =
                async move { futures::future::join_all(futures.into_iter().map(Pin::from)).await };
            #[cfg(not(target_arch = "wasm32"))]
            {
                async_runtime.spawn(async move {
                    let resolved = fut.await;
                    resolved.into_iter().for_each(|event| {
                        let err = proxy.send_event(FlowEvent::Custom(event));
                        if let Err(err) = err {
                            log::error!("{}", err);
                            panic!("Event loop was cloesed before all events could be processed.")
                        }
                    });
                });
            }

            #[cfg(target_arch = "wasm32")]
            {
                wasm_bindgen_futures::spawn_local(async move {
                    let resolved = fut.await;
                    for event in resolved {
                        assert!(proxy.send_event(FlowEvent::Custom(event)).is_ok());
                    }
                });
            }
        }
        // Mutate the state if the arch supports async, create an event otherwise
        Out::FutFn(futures) => {
            let events: Vec<Pin<Box<dyn Future<Output = Box<dyn FnOnce(&mut State)>>>>> =
                futures.into_iter().map(Pin::from).collect();
            let fut = async move { futures::future::join_all(events.into_iter()).await };
            #[cfg(not(target_arch = "wasm32"))]
            {
                let resolved: Vec<Box<dyn FnOnce(&mut State)>> = async_runtime.block_on(fut);
                resolved.into_iter().for_each(|mutation| {
                    mutation(state);
                });
            }

            #[cfg(target_arch = "wasm32")]
            {
                wasm_bindgen_futures::spawn_local(async move {
                    let resolved = fut.await;
                    for mutation in resolved {
                        assert!(proxy.send_event(FlowEvent::Mut(mutation)).is_ok());
                    }
                });
            }
        }
        Out::Load { path, pick_id } => spawn_load(
            #[cfg(not(target_arch = "wasm32"))]
            async_runtime,
            InitContext::from(&*ctx),
            proxy,
            recipient,
            vec![(path, pick_id)],
            None,
        ),
        Out::LoadBatch { paths, event } => spawn_load(
            #[cfg(not(target_arch = "wasm32"))]
            async_runtime,
            InitContext::from(&*ctx),
            proxy,
            recipient,
            paths,
            Some(event),
        ),
        Out::Configure(f) => f(ctx),
        Out::Forward(_) => {
            log::warn!("Out::Forward only has an effect when used from on_custom_events hook.");
        }
        #[cfg(feature = "audio")]
        Out::Audio(cmd) => {
            if let Some(path) = ctx.audio.apply(cmd) {
                spawn_sound_load(
                    #[cfg(not(target_arch = "wasm32"))]
                    async_runtime,
                    proxy,
                    ctx.audio.decoder(),
                    path,
                );
            }
        }
        Out::Composed(outs) => {
            for out in outs {
                handle_flow_output(
                    #[cfg(not(target_arch = "wasm32"))]
                    async_runtime,
                    state,
                    ctx,
                    proxy.clone(),
                    recipient,
                    out,
                );
            }
        }
        Out::Empty => (),
    }
}

/// Moves the `Out::Forward` events of an `on_custom_events` output (top level
/// or inside `Composed`) into `forwarded` and returns the rest.
fn take_forwarded<S, E: Send>(out: Out<S, E>, forwarded: &mut Vec<E>) -> Out<S, E> {
    match out {
        Out::Forward(event) => {
            forwarded.push(event);
            Out::Empty
        }
        Out::Composed(outs) => Out::Composed(
            outs.into_iter()
                .map(|out| take_forwarded(out, forwarded))
                .collect(),
        ),
        out => out,
    }
}

fn spawn_load<State: 'static, Event: Send + 'static>(
    #[cfg(not(target_arch = "wasm32"))] async_runtime: &tokio::runtime::Runtime,
    gpu: InitContext,
    proxy: winit::event_loop::EventLoopProxy<FlowEvent<State, Event>>,
    recipient: usize,
    paths: Vec<(String, PickId)>,
    event: Option<Event>,
) {
    let task = async move {
        let result = load_assets(paths, gpu).await;
        if proxy
            .send_event(FlowEvent::Loaded {
                recipient,
                event,
                result,
            })
            .is_err()
        {
            log::debug!("Event loop closed before asset delivery");
        }
    };
    #[cfg(not(target_arch = "wasm32"))]
    async_runtime.spawn(task);
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(task);
}

/// Loads a file requested by an `Out::Audio` command and hands it back via [`FlowEvent::SoundLoaded`].
#[cfg(feature = "audio")]
fn spawn_sound_load<State: 'static, Event: Send + 'static>(
    #[cfg(not(target_arch = "wasm32"))] async_runtime: &tokio::runtime::Runtime,
    proxy: winit::event_loop::EventLoopProxy<FlowEvent<State, Event>>,
    decoder: crate::audio::Decoder,
    path: String,
) {
    let task = async move {
        let sound = match crate::resources::texture::load_binary(&path).await {
            Ok(bytes) => decoder.decode(bytes).await,
            Err(err) => Err(err),
        };
        let sound = sound
            .inspect_err(|err| log::error!("Failed to load sound {path}: {err:#}"))
            .ok();
        if proxy
            .send_event(FlowEvent::SoundLoaded { path, sound })
            .is_err()
        {
            log::debug!("Event loop closed before sound delivery");
        }
    };
    #[cfg(not(target_arch = "wasm32"))]
    async_runtime.spawn(task);
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(task);
}

pub fn run<State: 'static + Default, Event: Send + 'static>(
    constructors: Vec<FlowConstructor<State, Event>>,
) -> anyhow::Result<()> {
    run_with(constructors, RunConfig::default())
}

/// Runs the flows like [`run`], with the device made as `run_config` asks (optional and
/// required features, limits).
pub fn run_with<State: 'static + Default, Event: Send + 'static>(
    constructors: Vec<FlowConstructor<State, Event>>,
    run_config: RunConfig,
) -> anyhow::Result<()> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        if let Err(e) = env_logger::try_init() {
            println!("Warning: Could not initialize logger: {}", e);
        };
    }

    #[cfg(target_arch = "wasm32")]
    {
        if let Err(e) = console_log::init_with_level(log::Level::Info) {
            log::warn!("Could not initialize console logger: {e}");
        }
    }

    #[cfg(all(feature = "integration-tests", target_os = "linux"))]
    let event_loop: EventLoop<FlowEvent<State, Event>> = {
        use winit::platform::wayland::EventLoopBuilderExtWayland;

        winit::event_loop::EventLoop::with_user_event()
            .with_any_thread(true)
            .build()
            .expect("Failed to create an event loop")
    };

    #[cfg(all(feature = "integration-tests", target_os = "windows"))]
    let event_loop: EventLoop<FlowEvent<State, Event>> = {
        use winit::platform::windows::EventLoopBuilderExtWindows;

        winit::event_loop::EventLoop::with_user_event()
            .with_any_thread(true)
            .build()
            .expect("Failed to create an event loop")
    };

    #[cfg(not(feature = "integration-tests"))]
    let event_loop: EventLoop<FlowEvent<State, Event>> = EventLoop::with_user_event().build()?;

    let app: App<State, Event> = App::new(&event_loop, constructors, run_config);

    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut app = app;
        event_loop.run_app(&mut app)?;
    }
    #[cfg(target_arch = "wasm32")]
    {
        use winit::platform::web::EventLoopExtWebSys;
        event_loop.spawn_app(app);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn take_forwarded_extracts_nested_forwards_and_keeps_the_rest() {
        let out: Out<(), u32> = Out::Composed(vec![
            Out::Forward(1),
            Out::Composed(vec![Out::Forward(2), Out::Configure(Box::new(|_| {}))]),
            Out::Empty,
        ]);
        let mut forwarded = Vec::new();
        let rest = take_forwarded(out, &mut forwarded);
        assert_eq!(forwarded, [1, 2]);
        let Out::Composed(rest) = rest else {
            panic!("structure kept")
        };
        assert!(matches!(rest[0], Out::Empty));
        let Out::Composed(inner) = &rest[1] else {
            panic!("nested structure kept")
        };
        assert!(matches!(inner[0], Out::Empty));
        assert!(matches!(inner[1], Out::Configure(_)));
    }

    #[test]
    fn take_forwarded_leaves_consuming_outputs_alone() {
        let mut forwarded = Vec::new();
        let rest = take_forwarded(Out::<(), u32>::Empty, &mut forwarded);
        assert!(forwarded.is_empty());
        assert!(matches!(rest, Out::Empty));
    }
}
