#![cfg(feature = "integration-tests")]
use cgmath::{Rad, Vector4};
use flow_ngin::{
    camera::Camera,
    context::Context,
    data_structures::{
        block::{BuildingBlocks, WorldCoordMesh},
        instance::Instance,
        model::{Material, Mesh, Model, ModelVertex},
        texture::Texture,
    },
    flow::{FlowConstructor, GraphicsFlow, ImageTestResult, Out},
    render::Render,
    resources::texture::diffuse_normal_layout,
    shadow::ShadowConfig,
};
use wgpu::util::DeviceExt;

struct Panel {
    caster: bool,
    frame: u32,
    blocks: Option<BuildingBlocks>,
}

impl GraphicsFlow<(), ()> for Panel {
    fn on_init(&mut self, ctx: &mut Context, _: &mut ()) -> Out<(), ()> {
        if !self.caster {
            ctx.camera.camera =
                Camera::new([0., 0., 5.], Rad(-std::f32::consts::FRAC_PI_2), Rad(0.));
            ctx.sun.direction = [1., 0., 1.];
            ctx.configure_shadows(ShadowConfig {
                resolution: 512,
                distance: 12.,
                ..Default::default()
            });
        }
        let device = &ctx.device;
        let vertices = [[-1., -1.], [1., -1.], [1., 1.], [-1., 1.]].map(|[x, y]| ModelVertex {
            position: [x, y, 0.],
            tex_coords: [0., 0.],
            normal: [0., 0., 1.],
            tangent: [1., 0., 0.],
            bitangent: [0., 1., 0.],
        });
        let buffer = |contents: &[u8], usage| {
            device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: None,
                contents,
                usage,
            })
        };
        let mesh = Mesh {
            name: "panel".into(),
            vertex_buffer: buffer(bytemuck::cast_slice(&vertices), wgpu::BufferUsages::VERTEX),
            index_buffer: buffer(
                bytemuck::cast_slice(&[0u32, 1, 2, 0, 2, 3]),
                wgpu::BufferUsages::INDEX,
            ),
            num_elements: 6,
            material: 0,
        };
        let white = Material::new(
            device,
            "white",
            Texture::from_color([255; 4], device, &ctx.queue),
            Texture::create_default_normal_map(1, 1, device, &ctx.queue),
            &diffuse_normal_layout(device),
        )
        .unwrap();
        let model = Model {
            meshes: vec![mesh],
            materials: vec![white],
        };
        let mut instance = Instance::new();
        instance.scale = if self.caster {
            [0.35, 0.35, 1.]
        } else {
            [2., 2., 1.]
        }
        .into();
        instance.position.z = if self.caster { 1. } else { 0. };
        self.blocks = Some(BuildingBlocks::from_model(
            u32::from(self.caster),
            device,
            model,
            vec![instance],
        ));
        Out::Empty
    }

    fn on_update(&mut self, _: &Context, _: &mut (), _: std::time::Duration) -> Out<(), ()> {
        self.frame += 1;
        if self.caster {
            return Out::Empty;
        }
        match self.frame {
            2 => Out::Configure(Box::new(|ctx| ctx.sun.direction = [-1., 0., 1.])),
            4 => Out::Configure(Box::new(|ctx| {
                let mut config = ctx.shadow_map().unwrap().config;
                config.transparent_casters = true;
                config.resolution = 256;
                ctx.configure_shadows(config);
            })),
            5 => Out::Configure(Box::new(Context::disable_shadows)),
            6 => Out::Configure(Box::new(|ctx| {
                ctx.sun.intensity = 0.;
                ctx.sun.ambient_color = [0., 1., 0.];
                ctx.sun.ambient_strength = 0.25;
            })),
            7 => Out::Configure(Box::new(|ctx| ctx.sun.ambient_strength = 0.)),
            _ => Out::Empty,
        }
    }

    fn on_render<'pass>(&self) -> Render<'_, 'pass> {
        let draw = self.blocks.as_ref().unwrap().to_instanced();
        match (self.caster, self.frame) {
            (true, 3..) => Render::Transparent(draw, Default::default()),
            (true, _) => Render::Default(draw),
            (false, 2) => Render::Transparent(
                draw,
                flow_ngin::pipelines::transparent::TransparencyUniform {
                    alpha: 1.,
                    ..Default::default()
                },
            ),
            (false, _) => Render::Defaults(vec![draw]),
        }
    }

    fn render_to_texture(
        &self,
        ctx: &Context,
        _: &mut (),
        image: &mut image::ImageBuffer<image::Rgba<u8>, wgpu::BufferView>,
    ) -> anyhow::Result<ImageTestResult> {
        if !self.caster {
            // Light from +X, +Z projects the smaller panel onto x = -1.
            let pixel = |x| {
                let p = ctx.projection.calc_matrix()
                    * ctx.camera.camera.calc_matrix()
                    * Vector4::new(x, 0., 0., 1.);
                let col = ((p.x / p.w + 1.) * 0.5 * image.width() as f32) as u32;
                image.get_pixel(col, image.height() / 2).0
            };
            let (left, right) = (i32::from(pixel(-1.)[0]), i32::from(pixel(1.)[0]));
            let expected = match self.frame {
                1 => right - left > 60,
                2 => left - right > 60, // Sun moved. A transparent surface receives shadows.
                3 => left > 160 && right > 160, // Transparent casters are off by default.
                4 => left - right > 60, // Opted in and resized the map.
                5 => {
                    ctx.shadow_map().is_none()
                        && ctx.sun.direction == [-1., 0., 1.]
                        && left > 160
                        && right > 160
                }
                6 => matches!(pixel(-1.), [0, 130..=140, 0, _]), // 0.25 linear green in sRGB.
                7.. => matches!(pixel(-1.), [0, 0, 0, _]),
                0 => return Ok(ImageTestResult::Waiting),
            };
            assert!(expected, "frame {}: left {left}, right {right}", self.frame);
            if self.frame < 7 {
                return Ok(ImageTestResult::Waiting);
            }
        }
        Ok(ImageTestResult::Passed)
    }
}

#[test]
fn standard_models_shadow_other_flows() {
    let flow = |caster| -> FlowConstructor<(), ()> {
        Box::new(move |_| {
            Box::pin(async move {
                Box::new(Panel {
                    caster,
                    frame: 0,
                    blocks: None,
                }) as Box<dyn GraphicsFlow<(), ()>>
            })
        })
    };
    flow_ngin::flow::run(vec![flow(false), flow(true)]).unwrap();
}
