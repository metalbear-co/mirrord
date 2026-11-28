//! The `receive-timeout` program, see [`layer_linux_app_outgoing::receive_timeout`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_outgoing::run(layer_linux_app_outgoing::receive_timeout::main);
}
