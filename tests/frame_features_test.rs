//! Optional features the adapter lacks are left out; the device starts.

#[cfg(feature = "integration-tests")]
mod frame_stages;

#[test]
#[cfg(feature = "integration-tests")]
fn optional_features_the_adapter_lacks_are_left_out() {
    frame_stages::run_with_every_optional_feature();
}
