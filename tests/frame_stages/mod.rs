//! Flows that exercise the frame stages (`flow_ngin::frame`), shared by the `frame_*_test`
//! files (one test each: a process can make only one event loop).
#![allow(dead_code)]

use std::cell::Cell;

use flow_ngin::{
    context::{AntiAliasing, Context, InitContext},
    data_structures::texture::Texture,
    flow::{FlowConstructor, GraphicsFlow, ImageTestResult, Out},
    frame::{FrameStage, FrameTargets, GpuWork, RunConfig, SceneTargets},
    render::Render,
};

/// A green quad over the left half of the screen at depth 0.5 (an opaque custom draw).
const QUAD_WGSL: &str = "
    @vertex
    fn vs_main(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
        var xs = array<f32, 6>(-1.0, 0.0, -1.0, 0.0, 0.0, -1.0);
        var ys = array<f32, 6>(-1.0, -1.0, 1.0, -1.0, 1.0, 1.0);
        return vec4<f32>(xs[i], ys[i], 0.5, 1.0);
    }
    @fragment
    fn fs_main() -> @location(0) vec4<f32> {
        return vec4<f32>(0.0, 1.0, 0.0, 1.0);
    }
";

/// Red wherever the depth buffer holds something nearer than the far plane.
const TINT_WGSL: &str = "
    @group(0) @binding(0) var depth: texture_depth_2d;
    @vertex
    fn vs_main(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
        let uv = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
        return vec4<f32>(uv * 2.0 - 1.0, 0.0, 1.0);
    }
    @fragment
    fn fs_main(@builtin(position) p: vec4<f32>) -> @location(0) vec4<f32> {
        if textureLoad(depth, vec2<i32>(p.xy), 0) >= 1.0 {
            discard;
        }
        return vec4<f32>(1.0, 0.0, 0.0, 1.0);
    }
";

/// The left half shows the last frame's right half.
const ECHO_WGSL: &str = "
    @group(0) @binding(0) var previous: texture_2d<f32>;
    @vertex
    fn vs_main(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
        let uv = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
        return vec4<f32>(uv * 2.0 - 1.0, 0.0, 1.0);
    }
    @fragment
    fn fs_main(@builtin(position) p: vec4<f32>) -> @location(0) vec4<f32> {
        let size = vec2<i32>(textureDimensions(previous));
        if i32(p.x) >= size.x / 2 {
            discard;
        }
        return textureLoad(previous, vec2<i32>(i32(p.x) + size.x / 2, i32(p.y)), 0);
    }
";

/// What `marks` holds, where it holds anything.
const COPY_WGSL: &str = "
    @group(0) @binding(0) var marks: texture_2d<f32>;
    @vertex
    fn vs_main(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
        let uv = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
        return vec4<f32>(uv * 2.0 - 1.0, 0.0, 1.0);
    }
    @fragment
    fn fs_main(@builtin(position) p: vec4<f32>) -> @location(0) vec4<f32> {
        let mark = textureLoad(marks, vec2<i32>(p.xy), 0);
        if mark.a == 0.0 {
            discard;
        }
        return mark;
    }
";

fn pipeline(
    ctx: &Context,
    wgsl: &str,
    layout: Option<&wgpu::BindGroupLayout>,
    depth: bool,
) -> wgpu::RenderPipeline {
    pipeline_with_samples(
        ctx,
        wgsl,
        layout,
        depth.then_some(true),
        ctx.anti_aliasing.sample_count(),
    )
}

/// A pipeline for the main pass that neither tests nor writes depth.
fn overlay_pipeline(
    ctx: &Context,
    wgsl: &str,
    layout: &wgpu::BindGroupLayout,
) -> wgpu::RenderPipeline {
    pipeline_with_samples(
        ctx,
        wgsl,
        Some(layout),
        Some(false),
        ctx.anti_aliasing.sample_count(),
    )
}

fn pipeline_with_samples(
    ctx: &Context,
    wgsl: &str,
    layout: Option<&wgpu::BindGroupLayout>,
    // With a depth attachment: whether the pipeline tests and writes depth (else neither).
    depth: Option<bool>,
    samples: u32,
) -> wgpu::RenderPipeline {
    let device = &ctx.device;
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("stage test"),
        source: wgpu::ShaderSource::Wgsl(wgsl.into()),
    });
    let layouts: Vec<Option<&wgpu::BindGroupLayout>> = layout.into_iter().map(Some).collect();
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("stage test"),
        bind_group_layouts: &layouts,
        immediate_size: 0,
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("stage test"),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module: &module,
            entry_point: Some("vs_main"),
            buffers: &[],
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: &module,
            entry_point: Some("fs_main"),
            targets: &[Some(wgpu::ColorTargetState {
                format: ctx.scene_format(),
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            })],
            compilation_options: Default::default(),
        }),
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: depth.map(|test| wgpu::DepthStencilState {
            format: Texture::DEPTH_FORMAT,
            depth_write_enabled: Some(test),
            depth_compare: Some(if test {
                wgpu::CompareFunction::Less
            } else {
                wgpu::CompareFunction::Always
            }),
            stencil: wgpu::StencilState::default(),
            bias: wgpu::DepthBiasState::default(),
        }),
        multisample: wgpu::MultisampleState {
            count: samples,
            ..Default::default()
        },
        multiview_mask: None,
        cache: None,
    })
}

fn texture_layout(ctx: &Context, sample_type: wgpu::TextureSampleType) -> wgpu::BindGroupLayout {
    ctx.device
        .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("stage test"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type,
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            }],
        })
}

/// Records a fullscreen triangle with `pipeline`, reading `source`, onto the scene.
fn draw_on_scene(
    ctx: &Context,
    targets: &FrameTargets<'_>,
    encoder: &mut wgpu::CommandEncoder,
    pipeline: &wgpu::RenderPipeline,
    layout: &wgpu::BindGroupLayout,
    source: &wgpu::TextureView,
) {
    let bind_group = ctx.device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("stage test"),
        layout,
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::TextureView(source),
        }],
    });
    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("stage test"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: targets.color_attachment,
            resolve_target: targets.color_resolve,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Load,
                store: wgpu::StoreOp::Store,
            },
            depth_slice: None,
        })],
        ..Default::default()
    });
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, &bind_group, &[]);
    pass.draw(0..3, 0..1);
}

fn pixel(texture: &image::ImageBuffer<image::Rgba<u8>, wgpu::BufferView>, x_share: f32) -> [u8; 4] {
    let (w, h) = (texture.width(), texture.height());
    texture.get_pixel((w as f32 * x_share) as u32, h / 2).0
}

/// The opaque quad, then a tint that reads the depth buffer after the opaque phase.
struct DepthTint {
    anti_aliasing: AntiAliasing,
    pipelines: Option<(
        wgpu::RenderPipeline,
        wgpu::RenderPipeline,
        wgpu::BindGroupLayout,
    )>,
    frames: Cell<u32>,
}

impl GraphicsFlow<(), ()> for DepthTint {
    fn on_init(&mut self, ctx: &mut Context, _: &mut ()) -> Out<(), ()> {
        ctx.configure_anti_aliasing(self.anti_aliasing);
        ctx.clear_colour = wgpu::Color::BLACK;
        let layout = texture_layout(ctx, wgpu::TextureSampleType::Depth);
        self.pipelines = Some((
            pipeline(ctx, QUAD_WGSL, None, true),
            pipeline(ctx, TINT_WGSL, Some(&layout), false),
            layout,
        ));
        Out::Empty
    }

    fn on_render<'pass>(&self) -> Render<'_, 'pass> {
        let Some((quad, _, _)) = &self.pipelines else {
            return Render::None;
        };
        Render::CustomOpaque(Box::new(move |_, pass| {
            pass.set_pipeline(quad);
            pass.draw(0..6, 0..1);
        }))
    }

    fn on_gpu_work(&self, stage: FrameStage) -> Vec<GpuWork<'_>> {
        let Some((_, tint, layout)) = &self.pipelines else {
            return Vec::new();
        };
        if stage != FrameStage::AfterOpaque {
            return Vec::new();
        }
        vec![Box::new(move |ctx, targets, encoder| {
            assert_eq!(targets.stage, FrameStage::AfterOpaque);
            let depth = targets.depth.expect("depth is readable here");
            draw_on_scene(ctx, targets, encoder, tint, layout, depth);
        })]
    }

    fn render_to_texture(
        &self,
        _: &Context,
        _: &mut (),
        texture: &mut image::ImageBuffer<image::Rgba<u8>, wgpu::BufferView>,
    ) -> Result<ImageTestResult, anyhow::Error> {
        self.frames.set(self.frames.get() + 1);
        if self.frames.get() < 2 {
            return Ok(ImageTestResult::Waiting);
        }
        // The quad's half is tinted red; the cleared half keeps the clear colour.
        assert_eq!(pixel(texture, 0.25), [255, 0, 0, 255]);
        assert_eq!(pixel(texture, 0.75), [0, 0, 0, 255]);
        Ok(ImageTestResult::Passed)
    }
}

pub fn run_depth_tint(anti_aliasing: AntiAliasing) {
    let flow: FlowConstructor<(), ()> = Box::new(move |_: InitContext| {
        Box::pin(async move {
            Box::new(DepthTint {
                anti_aliasing,
                pipelines: None,
                frames: Cell::new(0),
            }) as Box<dyn GraphicsFlow<(), ()>>
        })
    });
    flow_ngin::flow::run(vec![flow]).expect("runs");
}

/// The opaque quad; before the scene (its only stage work), a tint from the last frame's depth
/// into a texture of its own (the scene is cleared after `BeforeScene`), drawn onto the scene
/// in the main pass.
struct LastDepthTint {
    anti_aliasing: AntiAliasing,
    /// The quad, the tint into `marks`, the copy onto the scene; the depth's layout, `marks`,
    /// and the copy's bind group.
    resources: Option<(
        [wgpu::RenderPipeline; 3],
        wgpu::BindGroupLayout,
        wgpu::TextureView,
        wgpu::BindGroup,
    )>,
    frames: Cell<u32>,
}

impl GraphicsFlow<(), ()> for LastDepthTint {
    fn on_init(&mut self, ctx: &mut Context, _: &mut ()) -> Out<(), ()> {
        ctx.configure_anti_aliasing(self.anti_aliasing);
        ctx.clear_colour = wgpu::Color::BLACK;
        let depth_layout = texture_layout(ctx, wgpu::TextureSampleType::Depth);
        let color_layout = texture_layout(ctx, wgpu::TextureSampleType::Float { filterable: true });
        let marks = ctx
            .device
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("stage test marks"),
                size: wgpu::Extent3d {
                    width: ctx.config.width,
                    height: ctx.config.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: ctx.scene_format(),
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            })
            .create_view(&wgpu::TextureViewDescriptor::default());
        let copy_group = ctx.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("stage test"),
            layout: &color_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&marks),
            }],
        });
        self.resources = Some((
            [
                pipeline(ctx, QUAD_WGSL, None, true),
                pipeline_with_samples(ctx, TINT_WGSL, Some(&depth_layout), None, 1),
                overlay_pipeline(ctx, COPY_WGSL, &color_layout),
            ],
            depth_layout,
            marks,
            copy_group,
        ));
        Out::Empty
    }

    fn on_render<'pass>(&self) -> Render<'_, 'pass> {
        let Some(([quad, _, copy], _, _, copy_group)) = &self.resources else {
            return Render::None;
        };
        Render::CustomOpaque(Box::new(move |_, pass| {
            pass.set_pipeline(quad);
            pass.draw(0..6, 0..1);
            pass.set_pipeline(copy);
            pass.set_bind_group(0, copy_group, &[]);
            pass.draw(0..3, 0..1);
        }))
    }

    fn on_gpu_work(&self, stage: FrameStage) -> Vec<GpuWork<'_>> {
        let Some(([_, tint, _], depth_layout, marks, _)) = &self.resources else {
            return Vec::new();
        };
        if stage != FrameStage::BeforeScene {
            return Vec::new();
        }
        vec![Box::new(move |ctx, targets, encoder| {
            let Some(depth) = targets.depth else { return };
            let bind_group = ctx.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("stage test"),
                layout: depth_layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(depth),
                }],
            });
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("stage test marks"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: marks,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                ..Default::default()
            });
            pass.set_pipeline(tint);
            pass.set_bind_group(0, &bind_group, &[]);
            pass.draw(0..3, 0..1);
        })]
    }

    fn render_to_texture(
        &self,
        _: &Context,
        _: &mut (),
        texture: &mut image::ImageBuffer<image::Rgba<u8>, wgpu::BufferView>,
    ) -> Result<ImageTestResult, anyhow::Error> {
        self.frames.set(self.frames.get() + 1);
        if self.frames.get() < 3 {
            return Ok(ImageTestResult::Waiting);
        }
        // Where the last frame drew, red; its cleared half stays the clear colour.
        assert_eq!(pixel(texture, 0.25), [255, 0, 0, 255]);
        assert_eq!(pixel(texture, 0.75), [0, 0, 0, 255]);
        Ok(ImageTestResult::Passed)
    }
}

pub fn run_last_depth_tint(anti_aliasing: AntiAliasing) {
    let flow: FlowConstructor<(), ()> = Box::new(move |_: InitContext| {
        Box::pin(async move {
            Box::new(LastDepthTint {
                anti_aliasing,
                resources: None,
                frames: Cell::new(0),
            }) as Box<dyn GraphicsFlow<(), ()>>
        })
    });
    flow_ngin::flow::run(vec![flow]).expect("runs");
}

/// Clears to red and blue on alternate frames; after the scene, the left half shows the
/// last frame's right half.
struct Echo {
    pipeline: Option<(wgpu::RenderPipeline, wgpu::BindGroupLayout)>,
    frames: Cell<u32>,
}

fn clear_colour(frame: u32) -> wgpu::Color {
    if frame % 2 == 0 {
        wgpu::Color::RED
    } else {
        wgpu::Color::BLUE
    }
}

impl GraphicsFlow<(), ()> for Echo {
    fn on_init(&mut self, ctx: &mut Context, _: &mut ()) -> Out<(), ()> {
        ctx.enable_scene_targets(SceneTargets {
            previous_color: true,
        });
        ctx.clear_colour = clear_colour(0);
        let layout = texture_layout(ctx, wgpu::TextureSampleType::Float { filterable: true });
        self.pipeline = Some((pipeline(ctx, ECHO_WGSL, Some(&layout), false), layout));
        Out::Empty
    }

    fn on_update(&mut self, _: &Context, _: &mut (), _: std::time::Duration) -> Out<(), ()> {
        let colour = clear_colour(self.frames.get());
        Out::Configure(Box::new(move |ctx| ctx.clear_colour = colour))
    }

    fn on_gpu_work(&self, stage: FrameStage) -> Vec<GpuWork<'_>> {
        let Some((echo, layout)) = &self.pipeline else {
            return Vec::new();
        };
        if stage != FrameStage::AfterScene {
            return Vec::new();
        }
        vec![Box::new(move |ctx, targets, encoder| {
            assert!(targets.color.is_some(), "scene targets are on");
            if let Some(previous) = targets.previous_color {
                draw_on_scene(ctx, targets, encoder, echo, layout, previous);
            }
        })]
    }

    fn render_to_texture(
        &self,
        _: &Context,
        _: &mut (),
        texture: &mut image::ImageBuffer<image::Rgba<u8>, wgpu::BufferView>,
    ) -> Result<ImageTestResult, anyhow::Error> {
        let frame = self.frames.get();
        self.frames.set(frame + 1);
        if frame < 3 {
            return Ok(ImageTestResult::Waiting);
        }
        let rgba = |c: wgpu::Color| {
            [
                (c.r * 255.0) as u8,
                (c.g * 255.0) as u8,
                (c.b * 255.0) as u8,
                255,
            ]
        };
        // `frames` counts rendered frames; this frame was cleared with `clear_colour(frame)`,
        // the one before with the other colour.
        assert_eq!(
            pixel(texture, 0.75),
            rgba(clear_colour(frame)),
            "this frame"
        );
        assert_eq!(
            pixel(texture, 0.25),
            rgba(clear_colour(frame + 1)),
            "the last frame"
        );
        Ok(ImageTestResult::Passed)
    }
}

/// Asks for every optional feature: the device gets those the adapter has, and starts.
struct Features;

impl GraphicsFlow<(), ()> for Features {
    fn on_init(&mut self, ctx: &mut Context, _: &mut ()) -> Out<(), ()> {
        assert_eq!(ctx.features(), ctx.device.features());
        assert!(ctx.limits().max_texture_dimension_2d >= 2048);
        Out::Empty
    }

    fn render_to_texture(
        &self,
        _: &Context,
        _: &mut (),
        _: &mut image::ImageBuffer<image::Rgba<u8>, wgpu::BufferView>,
    ) -> Result<ImageTestResult, anyhow::Error> {
        Ok(ImageTestResult::Passed)
    }
}

pub fn run_echo() {
    let flow: FlowConstructor<(), ()> = Box::new(|_: InitContext| {
        Box::pin(async move {
            Box::new(Echo {
                pipeline: None,
                frames: Cell::new(0),
            }) as Box<dyn GraphicsFlow<(), ()>>
        })
    });
    flow_ngin::flow::run(vec![flow]).expect("runs");
}

pub fn run_with_every_optional_feature() {
    let flow: FlowConstructor<(), ()> = Box::new(|_: InitContext| {
        Box::pin(async move { Box::new(Features) as Box<dyn GraphicsFlow<(), ()>> })
    });
    let config = RunConfig {
        optional_features: wgpu::Features::all(),
        ..RunConfig::default()
    };
    flow_ngin::flow::run_with(vec![flow], config).expect("runs");
}
