//! Directional lighting shared by all standard scene materials.
use crate::{context::Context, shadow};
use cgmath::{InnerSpace, Matrix4, SquareMatrix, Vector3};

/// Direction points from the scene towards the sun, in world space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sun {
    pub direction: [f32; 3],
    pub color: [f32; 3],
    pub intensity: f32,
    /// Linear RGB of indirect light, independent of the direct sun intensity.
    pub ambient_color: [f32; 3],
    pub ambient_strength: f32,
}

impl Default for Sun {
    fn default() -> Self {
        Self {
            direction: [-0.55, 0.68, 0.47],
            color: [1.0; 3],
            intensity: 1.0,
            ambient_color: [1.0; 3],
            ambient_strength: 0.1,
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

    pub fn ambient(self) -> [f32; 3] {
        self.ambient_color
            .map(|x| x * self.ambient_strength.max(0.0))
    }

    pub fn radiance(self) -> [f32; 3] {
        self.color.map(|x| x * self.intensity.max(0.0))
    }
}

// Matches pipelines/sun.wgsl. The depth pass reads only the first matrix.
#[repr(C)]
#[derive(bytemuck::Pod, bytemuck::Zeroable, Clone, Copy, Debug, PartialEq)]
struct Uniform {
    projection: [[f32; 4]; 4],
    direction: [f32; 3],
    shadow_strength: f32,
    color: [f32; 3],
    normal_offset: f32,
    ambient: [f32; 3],
    padding: f32,
}

#[derive(Debug)]
pub(crate) struct SunResources {
    pub layout: wgpu::BindGroupLayout,
    pub buffer: wgpu::Buffer,
    unshadowed: wgpu::BindGroup,
    previous: Option<Uniform>,
}

impl SunResources {
    pub fn new(device: &wgpu::Device) -> Self {
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("sun parameters"),
            size: std::mem::size_of::<Uniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let layout = mk_bind_group_layout(device);
        // Keep one pipeline layout even without a map. The shader skips this texture.
        let empty = shadow::depth_view(device, 1);
        let unshadowed = mk_bind_group(device, &layout, &buffer, &empty);
        Self {
            layout,
            buffer,
            unshadowed,
            previous: None,
        }
    }

    pub fn with_depth(&self, device: &wgpu::Device, depth: &wgpu::TextureView) -> wgpu::BindGroup {
        mk_bind_group(device, &self.layout, &self.buffer, depth)
    }
}

impl Context {
    /// Group 2 for the standard scene pipelines, with or without a shadow map.
    pub fn sun_bind_group(&self) -> &wgpu::BindGroup {
        self.shadow_map()
            .map_or(&self.sun_gpu.unshadowed, |map| &map.lighting)
    }

    pub(crate) fn prepare_sun(
        &mut self,
        projection_override: impl FnOnce() -> Option<Matrix4<f32>>,
    ) -> Matrix4<f32> {
        let config = self.shadow_map().map(|map| map.config);
        let projection = config.map_or_else(Matrix4::identity, |config| {
            projection_override().unwrap_or_else(|| {
                config.camera_projection(self.sun, &self.camera.camera, [0.; 3].into())
            })
        });
        let uniform = Uniform {
            projection: projection.into(),
            direction: self.sun.unit_direction().into(),
            shadow_strength: config.map_or(0., |c| c.strength.clamp(0., 1.)),
            color: self.sun.radiance(),
            normal_offset: config.map_or(0., |c| c.normal_offset()),
            ambient: self.sun.ambient(),
            padding: 0.,
        };
        if self.sun_gpu.previous != Some(uniform) {
            self.queue
                .write_buffer(&self.sun_gpu.buffer, 0, bytemuck::bytes_of(&uniform));
            self.sun_gpu.previous = Some(uniform);
        }
        projection
    }
}

fn mk_bind_group_layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    use wgpu::*;
    let uniform = BindingType::Buffer {
        ty: BufferBindingType::Uniform,
        has_dynamic_offset: false,
        min_binding_size: None,
    };
    let entry = |binding, visibility, ty| BindGroupLayoutEntry {
        binding,
        visibility,
        ty,
        count: None,
    };
    device.create_bind_group_layout(&BindGroupLayoutDescriptor {
        label: Some("scene lighting"),
        entries: &[
            entry(0, ShaderStages::VERTEX_FRAGMENT, uniform),
            entry(
                1,
                ShaderStages::FRAGMENT,
                BindingType::Texture {
                    sample_type: TextureSampleType::Depth,
                    view_dimension: TextureViewDimension::D2,
                    multisampled: false,
                },
            ),
            entry(
                2,
                ShaderStages::FRAGMENT,
                BindingType::Sampler(SamplerBindingType::Comparison),
            ),
        ],
    })
}

fn mk_bind_group(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    sun: &wgpu::Buffer,
    depth: &wgpu::TextureView,
) -> wgpu::BindGroup {
    use wgpu::*;
    let sampler = device.create_sampler(&SamplerDescriptor {
        compare: Some(CompareFunction::LessEqual),
        min_filter: FilterMode::Linear,
        mag_filter: FilterMode::Linear,
        ..Default::default()
    });
    let entry = |binding, resource| BindGroupEntry { binding, resource };
    device.create_bind_group(&BindGroupDescriptor {
        layout,
        label: Some("scene lighting"),
        entries: &[
            entry(0, sun.as_entire_binding()),
            entry(1, BindingResource::TextureView(depth)),
            entry(2, BindingResource::Sampler(&sampler)),
        ],
    })
}
