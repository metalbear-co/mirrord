//! The `failed-send` program, see [`layer_linux_app_outgoing::failed_send`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_outgoing::run(layer_linux_app_outgoing::failed_send::main);
}
