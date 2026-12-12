#[allow(dead_code)]
pub(crate) fn missing_dependency(reason: &str) {
    eprintln!("AVOCET_E2E_SKIP: {reason}");
    assert!(
        std::env::var("AVOCET_REQUIRE_E2E").as_deref() != Ok("1"),
        "required E2E dependency missing: {reason}"
    );
}

#[allow(dead_code)]
pub(crate) fn gpu_backends() -> Vec<String> {
    let Ok(backends) = std::env::var("AVOCET_TEST_GPU") else {
        missing_dependency("set AVOCET_TEST_GPU to a GPU backend");
        return Vec::new();
    };
    backends
        .split(',')
        .map(|backend| {
            assert!(
                matches!(backend, "cuda" | "vulkan" | "metal"),
                "unsupported AVOCET_TEST_GPU backend {backend:?}"
            );
            backend.to_owned()
        })
        .collect()
}
