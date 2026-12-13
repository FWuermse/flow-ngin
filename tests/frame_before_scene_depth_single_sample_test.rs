//! Before the scene, the readable depth is the last frame's whole scene, without anti-aliasing.

#[cfg(feature = "integration-tests")]
mod frame_stages;

#[test]
#[cfg(feature = "integration-tests")]
fn the_last_frames_single_sample_depth_is_readable_before_the_scene() {
    frame_stages::run_last_depth_tint(flow_ngin::context::AntiAliasing::None);
}
