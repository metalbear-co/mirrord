//! The `connect-deadline` program, see [`layer_linux_app_outgoing::connect_deadline`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_outgoing::run(layer_linux_app_outgoing::connect_deadline::main);
}
