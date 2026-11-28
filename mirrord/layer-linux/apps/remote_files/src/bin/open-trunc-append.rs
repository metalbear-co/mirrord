//! The `open-trunc-append` program, see [`layer_linux_app_remote_files::helpers::open_trunc_append`].

fn main() -> impl std::process::Termination {
    #[cfg(target_os = "linux")]
    layer_linux_app_remote_files::helpers::open_trunc_append::main()
}
