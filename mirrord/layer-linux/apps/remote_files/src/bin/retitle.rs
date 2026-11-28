//! The `retitle` program, see [`layer_linux_app_remote_files::skip::retitle`].

fn main() -> impl std::process::Termination {
    #[cfg(target_os = "linux")]
    layer_linux_app_remote_files::skip::retitle::main()
}
