//! The `udp-unconnected` program, see [`outgoing_traffic::udp_unconnected`].

fn main() {
    #[cfg(target_os = "linux")]
    outgoing_traffic::run(outgoing_traffic::udp_unconnected::main);
}
