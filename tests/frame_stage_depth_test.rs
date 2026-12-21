//! GPU work after the opaque phase reads this frame's depth and draws onto the scene.

#[cfg(feature = "integration-tests")]
mod frame_stages;

#[test]
#[cfg(feature = "integration-tests")]
fn work_after_the_opaque_phase_reads_depth_and_draws_on_the_scene() {
    frame_stages::run_depth_tint(flow_ngin::context::AntiAliasing::None);
}
