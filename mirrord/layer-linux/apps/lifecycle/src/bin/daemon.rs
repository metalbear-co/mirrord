//! The `daemon` program, see [`layer_linux_app_lifecycle::daemon`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_lifecycle::daemon::main();
}
