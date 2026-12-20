//! One directional shadow map shared by standard draws and custom casters.
use crate::{
    camera::{Camera, OPENGL_TO_WGPU_MATRIX},
    context::Context,
    data_structures::{
        instance::InstanceRaw,
        model::{ModelVertex, Vertex},
    },
    render::{Geometry, Instanced},
    resources::texture::diffuse_normal_layout,
};
use cgmath::{EuclideanSpace, InnerSpace, Matrix4, Point3, Vector3, ortho};
use wgpu::*;

pub const FORMAT: TextureFormat = TextureFormat::Depth32Float;

/// Direction points from the scene towards the sun, in world space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sun {
    pub direction: [f32; 3],
    pub color: [f32; 3],
    pub intensity: f32,
}

impl Default for Sun {
    fn default() -> Self {
        Self {
            direction: [-0.55, 0.68, 0.47],
            color: [1.0; 3],
            intensity: 1.0,
        }
    }
}

impl Sun {
    pub fn unit_direction(self) -> Vector3<f32> {
        let v = Vector3::from(self.direction);
        if v.magnitude2().is_finite() && v.magnitude2() > 1e-12 {
            v.normalize()
        } else {
            Vector3::unit_y()
        }
    }

    pub fn radiance(self) -> [f32; 3] {
        self.color.map(|x| x * self.intensity.max(0.0))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShadowConfig {
    pub resolution: u32,
    pub distance: f32,
    pub strength: f32,
    pub transparent_casters: bool,
}

impl Default for ShadowConfig {
    fn default() -> Self {
        Self {
            resolution: 2048,
            distance: 512.,
            strength: 0.98,
            transparent_casters: false,
        }
    }
}

impl ShadowConfig {
    pub fn texel_size(self) -> f32 {
        self.distance / self.resolution as f32
    }

    /// Move the receiver a little over one texel to avoid self-shadowing on slopes.
    pub fn normal_offset(self) -> f32 {
        self.texel_size() * 1.2
    }

    /// Snap in world space even if rendering is relative to a moving origin.
    pub fn projection(self, sun: Sun, centre: Vector3<f32>, origin: Vector3<f64>) -> Matrix4<f32> {
        let sun = sun.unit_direction();
        let up = if sun.y.abs() > 0.99 {
            Vector3::unit_z()
        } else {
            Vector3::unit_y()
        };
        let right = up.cross(sun).normalize();
        let up = sun.cross(right);
        let texel = f64::from(self.texel_size());
        let snap = |axis: Vector3<f32>| {
            let from_origin = origin.dot(axis.cast().unwrap());
            (((f64::from(centre.dot(axis)) + from_origin) / texel).round() * texel - from_origin)
                as f32
        };
        let centre = right * snap(right) + up * snap(up) + sun * centre.dot(sun);
        let depth = self.distance.max(600.) * 2.;
        let eye = Point3::from_vec(centre + sun * (depth / 2.));
        let h = self.distance / 2.;
        OPENGL_TO_WGPU_MATRIX * ortho(-h, h, -h, h, 0., depth) * Matrix4::look_to_rh(eye, -sun, up)
    }

    pub fn camera_projection(
        self,
        sun: Sun,
        camera: &Camera,
        origin: Vector3<f64>,
    ) -> Matrix4<f32> {
        let f = camera.forward();
        let ahead = Vector3::new(f.x, 0., f.z);
        let centre =
            camera.position.to_vec() + ahead * (self.distance * 0.3 / ahead.magnitude().max(1e-5));
        self.projection(sun, centre, origin)
    }
}

#[repr(C)]
#[derive(bytemuck::Pod, bytemuck::Zeroable, Clone, Copy)]
pub(crate) struct Uniform {
    projection: [[f32; 4]; 4],
    direction_strength: [f32; 4],
    color_offset: [f32; 4],
}

impl Uniform {
    pub(crate) fn new(matrix: Matrix4<f32>, sun: Sun, config: ShadowConfig) -> Self {
        let [r, g, b] = sun.radiance();
        Self {
            projection: matrix.into(),
            direction_strength: sun
                .unit_direction()
                .extend(config.strength.clamp(0., 1.))
                .into(),
            color_offset: [r, g, b, config.normal_offset()],
        }
    }
}

pub(crate) fn uniform_buffer(device: &Device) -> Buffer {
    device.create_buffer(&BufferDescriptor {
        label: Some("sun parameters"),
        size: std::mem::size_of::<Uniform>() as u64,
        usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

pub(crate) fn depth_view(device: &Device, side: u32) -> TextureView {
    device
        .create_texture(&TextureDescriptor {
            label: Some("sun shadow map"),
            size: Extent3d {
                width: side,
                height: side,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: FORMAT,
            usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        })
        .create_view(&Default::default())
}

#[derive(Debug)]
pub struct ShadowMap {
    pub config: ShadowConfig,
    pub view: TextureView,
    pub(crate) lighting: BindGroup,
    pub(crate) uniform: Buffer,
    caster: BindGroup,
    models: [RenderPipeline; 4],
    terrain: RenderPipeline,
}

impl Context {
    /// Enable directional lighting and shadows. Call once at startup or when changing quality.
    pub fn configure_shadows(&mut self, mut config: ShadowConfig) {
        config.resolution = config
            .resolution
            .clamp(1, self.device.limits().max_texture_dimension_2d);
        assert!(config.distance.is_finite() && config.distance > 0.);
        if let Some(map) = self.shadows.as_mut()
            && map.config.resolution == config.resolution
        {
            map.config = config;
            return;
        }
        self.shadows = Some(ShadowMap::new(self, config));
    }

    /// Return to the original point light.
    pub fn disable_shadows(&mut self) {
        self.shadows = None;
    }
    pub fn shadow_map(&self) -> Option<&ShadowMap> {
        self.shadows.as_ref()
    }
}

impl ShadowMap {
    fn new(ctx: &Context, config: ShadowConfig) -> Self {
        let device = &ctx.device;
        let view = depth_view(device, config.resolution);
        let uniform = uniform_buffer(device);
        let lighting = crate::pipelines::light::mk_bind_group(
            device,
            &ctx.light.bind_group_layout,
            &ctx.light.buffer,
            &uniform,
            &view,
        );
        let layout = device.create_bind_group_layout(&BindGroupLayoutDescriptor {
            label: Some("sun projection"),
            entries: &[BindGroupLayoutEntry {
                binding: 0,
                visibility: ShaderStages::VERTEX,
                ty: BindingType::Buffer {
                    ty: BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let caster = device.create_bind_group(&BindGroupDescriptor {
            label: Some("sun projection"),
            layout: &layout,
            entries: &[BindGroupEntry {
                binding: 0,
                resource: uniform.as_entire_binding(),
            }],
        });
        let materials = diffuse_normal_layout(device);
        let shader = device.create_shader_module(include_wgsl!("pipelines/shadow_cast.wgsl"));
        let pipeline = |terrain: bool, tiled: bool, front_face| {
            let groups = [Some(&layout), Some(&materials)];
            let layout = device.create_pipeline_layout(&PipelineLayoutDescriptor {
                label: Some("shadow caster"),
                bind_group_layouts: if terrain { &groups[..1] } else { &groups },
                ..Default::default()
            });
            device.create_render_pipeline(&RenderPipelineDescriptor {
                label: Some("shadow caster"),
                layout: Some(&layout),
                vertex: VertexState {
                    module: &shader,
                    entry_point: Some(if tiled { "vs_tiled" } else { "vs_main" }),
                    buffers: &[Some(ModelVertex::desc()), Some(InstanceRaw::desc())],
                    compilation_options: Default::default(),
                },
                fragment: (!terrain).then_some(FragmentState {
                    module: &shader,
                    entry_point: Some("fs_cutout"),
                    targets: &[],
                    compilation_options: Default::default(),
                }),
                primitive: PrimitiveState {
                    front_face,
                    cull_mode: Some(Face::Back),
                    ..Default::default()
                },
                depth_stencil: Some(DepthStencilState {
                    format: FORMAT,
                    depth_write_enabled: Some(true),
                    depth_compare: Some(CompareFunction::LessEqual),
                    stencil: Default::default(),
                    bias: DepthBiasState {
                        constant: 2,
                        slope_scale: 1.5,
                        clamp: 0.,
                    },
                }),
                multisample: Default::default(),
                multiview_mask: None,
                cache: None,
            })
        };
        let models = std::array::from_fn(|i| {
            pipeline(
                false,
                i & 1 != 0,
                if i < 2 { FrontFace::Ccw } else { FrontFace::Cw },
            )
        });
        let terrain = pipeline(true, false, FrontFace::Ccw);
        Self {
            config,
            view,
            uniform,
            lighting,
            caster,
            models,
            terrain,
        }
    }

    pub(crate) fn draw_model(&self, pass: &mut RenderPass<'_>, draw: &Instanced<'_>) {
        if draw.amount == 0 {
            return;
        }
        let Some(count) = draw.checked_amount("shadow") else {
            return;
        };
        let index = 2 * usize::from(draw.front_face == FrontFace::Cw) + usize::from(draw.tiled);
        pass.set_pipeline(&self.models[index]);
        pass.set_bind_group(0, &self.caster, &[]);
        pass.set_vertex_buffer(1, draw.instance.slice(..));
        for mesh in &draw.model.meshes {
            pass.set_bind_group(1, &draw.model.materials[mesh.material].bind_group, &[]);
            pass.set_vertex_buffer(0, mesh.vertex_buffer.slice(..));
            pass.set_index_buffer(mesh.index_buffer.slice(..), IndexFormat::Uint32);
            pass.draw_indexed(0..mesh.num_elements, 0, 0..count);
        }
    }

    pub(crate) fn draw_terrain(&self, pass: &mut RenderPass<'_>, draw: &Geometry<'_>) {
        pass.set_pipeline(&self.terrain);
        pass.set_bind_group(0, &self.caster, &[]);
        pass.set_vertex_buffer(0, draw.vertex.slice(..));
        pass.set_vertex_buffer(1, draw.instance.slice(..));
        pass.set_index_buffer(draw.index.slice(..), IndexFormat::Uint16);
        pass.draw_indexed(0..draw.amount as u32, 0, 0..1);
    }

    /// Record a single clear and all depth draws. Also usable for offscreen captures.
    pub fn record(&self, encoder: &mut CommandEncoder, draw: impl FnOnce(&mut RenderPass<'_>)) {
        let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
            label: Some("sun shadows"),
            color_attachments: &[],
            depth_stencil_attachment: Some(RenderPassDepthStencilAttachment {
                view: &self.view,
                depth_ops: Some(Operations {
                    load: LoadOp::Clear(1.),
                    store: StoreOp::Store,
                }),
                stencil_ops: None,
            }),
            ..Default::default()
        });
        draw(&mut pass);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cgmath::Vector4;
    #[test]
    fn the_sun_view_maps_the_area_around_the_centre_into_the_shadow_map() {
        let sun = Vector3::new(0.45, 0.62, 0.64).normalize();
        let centre = Vector3::new(1000.0, 100.0, 1500.0);
        let m = ShadowConfig::default().projection(
            Sun {
                direction: sun.into(),
                ..Default::default()
            },
            centre,
            Vector3::new(0.0, 0.0, 0.0),
        );
        let clip = |p: Vector3<f32>| {
            let c = m * Vector4::new(p.x, p.y, p.z, 1.0);
            c.truncate() / c.w
        };
        let c = clip(centre);
        assert!(
            c.x.abs() < 0.01 && c.y.abs() < 0.01 && (0.0..1.0).contains(&c.z),
            "{c:?}"
        );
        assert!(clip(centre + sun * 50.0).z < c.z);
        let side = clip(centre + Vector3::new(200.0, 0.0, 0.0));
        assert!(side.x.abs() < 1.0 && side.y.abs() < 1.0);
    }

    #[test]
    fn shadow_texels_stay_on_the_world_when_the_origin_moves() {
        let sun = Vector3::new(0.45, 0.62, 0.64).normalize();
        let world_centre = Vector3::new(1000.3, 100.0, 1500.7);
        let origin = Vector3::new(1024.0, 0.0, 2048.0);
        let at_zero = ShadowConfig::default().projection(
            Sun {
                direction: sun.into(),
                ..Default::default()
            },
            world_centre,
            Vector3::new(0.0, 0.0, 0.0),
        );
        let moved = ShadowConfig::default().projection(
            Sun {
                direction: sun.into(),
                ..Default::default()
            },
            world_centre - origin,
            origin.cast().expect("finite"),
        );
        for p in [
            world_centre,
            world_centre + Vector3::new(37.0, -5.0, -120.0),
        ] {
            let a = at_zero * p.extend(1.0);
            let b = moved * (p - origin).extend(1.0);
            assert!(
                (a.x - b.x).abs() < 1e-4 && (a.y - b.y).abs() < 1e-4,
                "{a:?} {b:?}"
            );
        }
    }
}
