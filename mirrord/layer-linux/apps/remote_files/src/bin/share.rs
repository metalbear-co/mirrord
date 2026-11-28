//! The `share` program, see [`layer_linux_app_remote_files::checks::share`].

fn main() -> impl std::process::Termination {
    #[cfg(target_os = "linux")]
    layer_linux_app_remote_files::checks::share::main()
}
