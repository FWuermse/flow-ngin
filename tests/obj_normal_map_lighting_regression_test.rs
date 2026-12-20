#[cfg(feature = "integration-tests")]
use crate::common::test_utils::TestRender;

#[cfg(feature = "integration-tests")]
mod common;

#[cfg(feature = "integration-tests")]
use flow_ngin::data_structures::instance::Instance;

#[cfg(feature = "integration-tests")]
struct TwoModels(
    flow_ngin::data_structures::block::BuildingBlocks,
    flow_ngin::data_structures::block::BuildingBlocks,
);

#[cfg(feature = "integration-tests")]
impl<'a, 'pass> flow_ngin::context::GPUResource<'a, 'pass> for TwoModels {
    fn write_to_buffer(&mut self, queue: &wgpu::Queue, device: &wgpu::Device) {
        self.0.write_to_buffer(queue, device);
        self.1.write_to_buffer(queue, device);
    }

    fn write_to_buffer_offset(
        &mut self,
        queue: &wgpu::Queue,
        device: &wgpu::Device,
        offset: &Instance,
    ) {
        self.0.write_to_buffer_offset(queue, device, offset);
        self.1.write_to_buffer_offset(queue, device, offset);
    }

    fn get_render(&'a self) -> flow_ngin::render::Render<'a, 'pass> {
        flow_ngin::render::Render::Composed(vec![self.0.get_render(), self.1.get_render()])
    }
}

/// Regression test: two OBJ models with different normal maps (standard Z vs inverted Z)
/// must be lit from the same direction when sharing the same light source.
#[test]
#[cfg(feature = "integration-tests")]
fn obj_normal_map_lighting_direction_must_be_consistent() {
    use cgmath::{Rad, Rotation3, Vector4};
    use flow_ngin::{camera::Camera, flow::ImageTestResult};
    use flow_ngin::{
        context::{Context, InitContext},
        data_structures::block::BuildingBlocks,
    };
    golden_image_test!(async move |ctx: InitContext| {
        let rotation = flow_ngin::Quaternion::from_angle_y(cgmath::Deg(45.0));
        let cube = BuildingBlocks::new(
            0,
            &ctx.queue,
            &ctx.device,
            [-1.5, 0.0, 0.0].into(),
            rotation,
            1,
            "cube.obj",
        )
        .await;
        let slab = BuildingBlocks::new(
            1,
            &ctx.queue,
            &ctx.device,
            [1.5, 0.0, 0.0].into(),
            rotation,
            1,
            "half_slab.obj",
        )
        .await;
        TestRender::with_validator(
            TwoModels(cube, slab),
            &|ctx: &mut Context| {
                ctx.camera.camera =
                    Camera::new([0., 0.5, 5.], Rad(-std::f32::consts::FRAC_PI_2), Rad(0.));
                ctx.sun.direction = [-1., 0., 0.5];
                ctx.sun.ambient_strength = 0.;
            },
            &|ctx, _, image| {
                // Both models face the same way. Their -X faces should be bright and
                // their +Z faces dark even though the normal maps differ in handedness.
                let vp = ctx.projection.calc_matrix() * ctx.camera.camera.calc_matrix();
                for (centre, half_width) in [(-1.5, 0.5), (1.5, 0.25)] {
                    let brightness = |offset: f32, depth: f32| {
                        let p = vp * Vector4::new(centre + offset, 0.5, depth, 1.);
                        let x = ((p.x / p.w + 1.) * 0.5 * image.width() as f32) as u32;
                        let y = image.height() / 2;
                        // Average over the grain of the wood, including the dark centre seam.
                        let radius = image.height() / 16;
                        let mut sum = 0u32;
                        for row in y - radius..=y + radius {
                            for col in x - 4..=x + 4 {
                                let [r, g, b, _] = image.get_pixel(col, row).0;
                                sum += u32::from(r) + u32::from(g) + u32::from(b);
                            }
                        }
                        sum / ((2 * radius + 1) * 9 * 3)
                    };
                    let cos = std::f32::consts::FRAC_1_SQRT_2;
                    let lit = brightness(-half_width * cos, half_width * cos);
                    let dark = brightness(0.5 * cos, 0.5 * cos);
                    assert!(
                        lit > dark + 30,
                        "model at x={centre}: lit={lit}, dark={dark}"
                    );
                }
                Ok(ImageTestResult::Passed)
            },
        )
    });
}
