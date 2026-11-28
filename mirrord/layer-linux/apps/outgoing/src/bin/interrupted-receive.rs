//! The `interrupted-receive` program, see [`layer_linux_app_outgoing::interrupted_receive`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_outgoing::run(layer_linux_app_outgoing::interrupted_receive::main);
}
