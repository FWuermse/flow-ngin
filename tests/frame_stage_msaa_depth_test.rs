//! With anti-aliasing, the multisampled depth is resolved for the frame stages.

#[cfg(feature = "integration-tests")]
mod frame_stages;

#[test]
#[cfg(feature = "integration-tests")]
fn multisampled_depth_is_resolved_for_the_stages() {
    frame_stages::run_depth_tint(flow_ngin::context::AntiAliasing::MSAA4x);
}
