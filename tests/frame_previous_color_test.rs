//! With scene targets, the last frame's colour is readable.

#[cfg(feature = "integration-tests")]
mod frame_stages;

#[test]
#[cfg(feature = "integration-tests")]
fn the_last_frame_is_readable_with_scene_targets() {
    frame_stages::run_echo();
}
