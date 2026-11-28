//! The `open-path` program, see [`layer_linux_app_remote_files::helpers::open_path`].

fn main() -> impl std::process::Termination {
    #[cfg(target_os = "linux")]
    layer_linux_app_remote_files::helpers::open_path::main()
}
