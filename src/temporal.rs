//! Camera reprojection. History is kept separate from UI and scene captures.
use crate::context::{Context, TAAConfig};
use cgmath::{Matrix4, SquareMatrix, Vector3, Zero};
use wgpu::*;

const SEQUENCE: [[f32; 2]; 8] = [
    [0., -1. / 6.],
    [-0.25, 1. / 6.],
    [0.25, -7. / 18.],
    [-0.375, -1. / 18.],
    [0.125, 5. / 18.],
    [-0.125, -5. / 18.],
    [0.375, 1. / 18.],
    [-0.4375, 7. / 18.],
];

impl Context {
    pub fn temporal_coverage(&self) -> bool {
        self.anti_aliasing
            .taa()
            .is_some_and(|config| config.coverage)
    }

    /// Call on camera cuts or coordinate system changes.
    pub fn reset_temporal_history(&mut self) {
        self.frame.lighting_view = None;
        if let Some(t) = &mut self.frame.temporal {
            t.valid = false;
        }
    }

    /// Current subpixel sample. Custom renderers can rotate stochastic coverage with it.
    pub fn temporal_sample(&self) -> Option<usize> {
        self.anti_aliasing
            .taa()
            .map(|_| self.frame.frame_index as usize % SEQUENCE.len())
    }

    /// Offset for renderers jittering selected draws against a stable camera.
    pub fn temporal_jitter_ndc(&self) -> [f32; 2] {
        let Some(i) = self.temporal_sample() else {
            return [0.; 2];
        };
        let [x, y] = SEQUENCE[i];
        [
            2. * x / self.config.width.max(1) as f32,
            2. * y / self.config.height.max(1) as f32,
        ]
    }

    /// Use for drawing and depth reconstruction. Keep culling on the stable projection.
    pub fn render_projection(&self) -> Matrix4<f32> {
        let p = self.projection.calc_matrix();
        if self
            .anti_aliasing
            .taa()
            .is_none_or(|config| config.coverage)
        {
            return p;
        }
        let [x, y] = self.temporal_jitter_ndc();
        Matrix4::from_translation(Vector3::new(x, y, 0.)) * p
    }
}

#[derive(Debug)]
pub(crate) struct Temporal {
    pub raw: TextureView,
    history: [TextureView; 2],
    pipeline: RenderPipeline,
    params: Buffer,
    sampler: Sampler,
    pub valid: bool,
}

impl Temporal {
    pub fn new(device: &Device, size: [u32; 2], format: TextureFormat) -> Self {
        let texture = |format| {
            device
                .create_texture(&TextureDescriptor {
                    label: Some("TAA"),
                    size: Extent3d {
                        width: size[0],
                        height: size[1],
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: TextureDimension::D2,
                    format,
                    usage: TextureUsages::RENDER_ATTACHMENT
                        | TextureUsages::TEXTURE_BINDING
                        | TextureUsages::COPY_SRC,
                    view_formats: &[],
                })
                .create_view(&Default::default())
        };
        let shader = device.create_shader_module(include_wgsl!("temporal.wgsl"));
        let history_format = TextureFormat::Rgba16Float;
        let pipeline = device.create_render_pipeline(&RenderPipelineDescriptor {
            label: Some("TAA"),
            layout: None,
            vertex: VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(format.into()), Some(history_format.into())],
                compilation_options: Default::default(),
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });
        Self {
            raw: texture(format),
            history: [texture(history_format), texture(history_format)],
            pipeline,
            params: device.create_buffer(&BufferDescriptor {
                label: Some("TAA parameters"),
                size: 160,
                usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }),
            sampler: device.create_sampler(&SamplerDescriptor {
                mag_filter: FilterMode::Linear,
                min_filter: FilterMode::Linear,
                ..Default::default()
            }),
            valid: false,
        }
    }

    pub fn resolve(
        &self,
        ctx: &Context,
        encoder: &mut CommandEncoder,
        depth: &TextureView,
        output: &TextureView,
        view_proj: Matrix4<f32>,
        config: TAAConfig,
    ) {
        let frame = &ctx.frame;
        // Compose in double precision to keep subpixel accuracy at long view distances.
        let inverse = view_proj
            .cast::<f64>()
            .and_then(|v| v.invert())
            .unwrap_or_else(Matrix4::identity);
        let reprojection = frame
            .previous_view_proj
            .filter(|_| self.valid)
            .and_then(|v| v.cast::<f64>())
            .map(|p| p * inverse)
            .unwrap_or_else(Matrix4::zero);
        let matrices: [[[f32; 4]; 4]; 2] = [
            reprojection.cast().unwrap().into(),
            inverse.cast().unwrap().into(),
        ];
        ctx.queue
            .write_buffer(&self.params, 0, bytemuck::bytes_of(&matrices));
        let i = ctx.temporal_sample().unwrap();
        let [x, y] = SEQUENCE[i];
        let [px, py] = SEQUENCE[(i + SEQUENCE.len() - 1) % SEQUENCE.len()];
        let offset = if config.coverage {
            [0., 0.]
        } else {
            [px - x, y - py]
        };
        let detail = [
            offset[0],
            offset[1],
            config.detail,
            f32::from(config.show_mask),
            f32::from(config.coverage),
        ];
        ctx.queue
            .write_buffer(&self.params, 128, bytemuck::bytes_of(&detail));
        let group = ctx.device.create_bind_group(&BindGroupDescriptor {
            label: Some("TAA"),
            layout: &self.pipeline.get_bind_group_layout(0),
            entries: &[
                BindGroupEntry {
                    binding: 0,
                    resource: BindingResource::TextureView(&self.raw),
                },
                BindGroupEntry {
                    binding: 1,
                    resource: BindingResource::TextureView(depth),
                },
                BindGroupEntry {
                    binding: 2,
                    resource: BindingResource::TextureView(&self.history[1 - frame.current]),
                },
                BindGroupEntry {
                    binding: 3,
                    resource: BindingResource::Sampler(&self.sampler),
                },
                BindGroupEntry {
                    binding: 4,
                    resource: self.params.as_entire_binding(),
                },
            ],
        });
        let colors = [output, &self.history[frame.current]].map(|view| {
            Some(RenderPassColorAttachment {
                view,
                resolve_target: None,
                depth_slice: None,
                ops: Operations {
                    load: LoadOp::Clear(Color::BLACK),
                    store: StoreOp::Store,
                },
            })
        });
        let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
            label: Some("TAA"),
            color_attachments: &colors,
            ..Default::default()
        });
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.draw(0..3, 0..1);
    }
}

#[test]
fn jitter_is_subpixel_and_unique() {
    for (i, p) in SEQUENCE.iter().enumerate() {
        assert!(p.iter().all(|v| v.abs() < 0.5));
        assert!(!SEQUENCE[..i].contains(p));
    }
}

#[cfg(test)]
#[tokio::test]
async fn resizing_drops_accumulated_history() {
    let instance = Instance::new(InstanceDescriptor::new_without_display_handle());
    let adapter = instance
        .request_adapter(&RequestAdapterOptions::default())
        .await
        .unwrap();
    let (device, _) = adapter
        .request_device(&DeviceDescriptor::default())
        .await
        .unwrap();
    let format = TextureFormat::Rgba8UnormSrgb;
    let mut frame = crate::frame::FrameState::default();
    frame.scene_textures(&device, [32, 16], format);
    frame.temporal = Some(Temporal::new(&device, [32, 16], format));
    assert!(!frame.temporal.as_ref().unwrap().valid);
    frame.finish(Matrix4::identity());
    frame.scene_textures(&device, [32, 16], format);
    assert!(frame.temporal.as_ref().unwrap().valid);
    frame.scene_textures(&device, [16, 32], format);
    assert!(frame.temporal.is_none());
    assert!(!frame.previous_valid);
}
