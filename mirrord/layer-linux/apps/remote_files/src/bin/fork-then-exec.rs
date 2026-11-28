//! The `fork-then-exec` program, see [`layer_linux_app_remote_files::skip::fork_then_exec`].

fn main() -> impl std::process::Termination {
    #[cfg(target_os = "linux")]
    layer_linux_app_remote_files::skip::fork_then_exec::main()
}
