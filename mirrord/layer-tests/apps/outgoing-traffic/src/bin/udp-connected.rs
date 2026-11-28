//! The `udp-connected` program, see [`outgoing_traffic::udp_connected`].

fn main() {
    #[cfg(target_os = "linux")]
    outgoing_traffic::run(outgoing_traffic::udp_connected::main);
}
