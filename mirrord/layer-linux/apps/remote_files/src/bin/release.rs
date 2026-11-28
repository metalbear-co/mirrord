//! The `release` program, see [`layer_linux_app_remote_files::checks::release`].

fn main() -> impl std::process::Termination {
    #[cfg(target_os = "linux")]
    layer_linux_app_remote_files::checks::release::main()
}
