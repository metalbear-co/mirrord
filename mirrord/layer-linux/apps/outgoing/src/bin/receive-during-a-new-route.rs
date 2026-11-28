//! The `receive-during-a-new-route` program, see [`layer_linux_app_outgoing::receive_during_a_new_route`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_outgoing::run(layer_linux_app_outgoing::receive_during_a_new_route::main);
}
