//! The `read` program, see [`layer_linux_app_hang::read`].

fn main() -> impl std::process::Termination {
    #[cfg(target_os = "linux")]
    layer_linux_app_hang::read::main()
}
