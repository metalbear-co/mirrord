//! The `ipv6-socket` program, see [`outgoing_traffic::ipv6_socket`].

fn main() {
    #[cfg(target_os = "linux")]
    outgoing_traffic::run(outgoing_traffic::ipv6_socket::main);
}
