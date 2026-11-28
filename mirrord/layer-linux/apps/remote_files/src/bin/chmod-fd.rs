//! The `chmod-fd` program, see [`layer_linux_app_remote_files::helpers::chmod_fd`].

fn main() -> impl std::process::Termination {
    #[cfg(target_os = "linux")]
    layer_linux_app_remote_files::helpers::chmod_fd::main()
}
