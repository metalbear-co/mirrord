//! The worker process of the jq sandbox. [`mirrord_jaq::sandbox::Sandbox`] starts one for each
//! worker it needs, and nothing else should run it.

#[cfg(target_os = "linux")]
fn main() {
    std::process::exit(mirrord_jaq::sandbox::worker_main())
}

/// Off Linux the sandbox evaluates in-process and starts no worker.
#[cfg(not(target_os = "linux"))]
fn main() {
    std::process::exit(1)
}
