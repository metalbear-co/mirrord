//! The `exit-code` program, see [`layer_linux_app_basic::exit_code`].

fn main() -> impl std::process::Termination {
    #[cfg(target_os = "linux")]
    layer_linux_app_basic::exit_code::main()
}
