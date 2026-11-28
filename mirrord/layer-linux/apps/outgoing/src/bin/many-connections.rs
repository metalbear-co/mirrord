//! The `many-connections` program, see [`layer_linux_app_outgoing::many_connections`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_outgoing::run(layer_linux_app_outgoing::many_connections::main);
}
