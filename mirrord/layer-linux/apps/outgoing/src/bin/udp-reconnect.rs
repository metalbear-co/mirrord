//! The `udp-reconnect` program, see [`layer_linux_app_outgoing::udp_reconnect`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_outgoing::run(layer_linux_app_outgoing::udp_reconnect::main);
}
