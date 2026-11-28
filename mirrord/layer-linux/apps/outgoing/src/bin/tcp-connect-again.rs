//! The `tcp-connect-again` program, see [`layer_linux_app_outgoing::tcp_connect_again`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_outgoing::run(layer_linux_app_outgoing::tcp_connect_again::main);
}
