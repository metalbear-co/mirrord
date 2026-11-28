//! The `openat-during-close` program, see [`layer_linux_app_remote_files::helpers::openat_during_close`].

fn main() -> impl std::process::Termination {
    #[cfg(target_os = "linux")]
    layer_linux_app_remote_files::helpers::openat_during_close::main()
}
