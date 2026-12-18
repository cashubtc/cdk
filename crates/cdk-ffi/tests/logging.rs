//! Keep the process-wide tracing subscriber isolated from other FFI tests.

#![cfg(not(target_os = "android"))]

#[test]
fn logging_preserves_host_subscriber() {
    tracing::subscriber::set_global_default(tracing_subscriber::registry())
        .expect("test process should have no subscriber");

    cdk_ffi::init_default_logging();
    cdk_ffi::init_logging("debug".to_string());

    tracing::dispatcher::get_default(|dispatch| {
        assert!(dispatch.is::<tracing_subscriber::Registry>());
    });
}
