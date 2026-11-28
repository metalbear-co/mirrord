//! The `signal-info` program, see [`layer_linux_app_lifecycle::signal_info`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_lifecycle::signal_info::main();
}
