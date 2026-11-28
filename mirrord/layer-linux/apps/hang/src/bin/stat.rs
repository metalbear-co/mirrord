//! The `stat` program, see [`layer_linux_app_hang::stat`].

fn main() -> impl std::process::Termination {
    #[cfg(target_os = "linux")]
    layer_linux_app_hang::stat::main()
}
