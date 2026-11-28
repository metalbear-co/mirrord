//! The `sendmmsg-local-and-remote` program, see [`layer_linux_app_outgoing::sendmmsg_local_and_remote`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_outgoing::run(layer_linux_app_outgoing::sendmmsg_local_and_remote::main);
}
