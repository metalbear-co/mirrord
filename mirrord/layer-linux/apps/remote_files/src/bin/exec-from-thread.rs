//! The `exec-from-thread` program, see [`layer_linux_app_remote_files::skip::exec_from_thread`].

fn main() -> impl std::process::Termination {
    #[cfg(target_os = "linux")]
    layer_linux_app_remote_files::skip::exec_from_thread::main()
}
