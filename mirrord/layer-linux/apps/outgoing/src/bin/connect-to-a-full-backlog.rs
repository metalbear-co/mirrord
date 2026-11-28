//! The `connect-to-a-full-backlog` program, see [`layer_linux_app_outgoing::connect_to_a_full_backlog`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_outgoing::run(layer_linux_app_outgoing::connect_to_a_full_backlog::main);
}
