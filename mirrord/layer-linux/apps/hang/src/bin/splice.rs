//! The `splice` program, see [`layer_linux_app_hang::splice`].

fn main() -> impl std::process::Termination {
    #[cfg(target_os = "linux")]
    layer_linux_app_hang::splice::main()
}
