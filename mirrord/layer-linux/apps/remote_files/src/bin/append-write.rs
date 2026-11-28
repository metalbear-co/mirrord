//! The `append-write` program, see [`layer_linux_app_remote_files::helpers::append_write`].

fn main() -> impl std::process::Termination {
    #[cfg(target_os = "linux")]
    layer_linux_app_remote_files::helpers::append_write::main()
}
