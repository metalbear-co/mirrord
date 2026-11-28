//! The `udp-connect-takes-the-route-over` program, see [`layer_linux_app_outgoing::udp_connect_takes_the_route_over`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_outgoing::run(layer_linux_app_outgoing::udp_connect_takes_the_route_over::main);
}
