//! The `raise-signal` program, see [`layer_linux_app_lifecycle::raise_signal`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_lifecycle::raise_signal::main();
}
