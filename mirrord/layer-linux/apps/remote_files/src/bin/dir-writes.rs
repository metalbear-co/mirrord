//! The `dir-writes` program, see [`layer_linux_app_remote_files::helpers::dir_writes`].

fn main() -> impl std::process::Termination {
    #[cfg(target_os = "linux")]
    layer_linux_app_remote_files::helpers::dir_writes::main()
}
