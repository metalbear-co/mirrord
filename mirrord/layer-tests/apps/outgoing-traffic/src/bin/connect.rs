//! The `connect` program, see [`outgoing_traffic::connect`].

fn main() {
    #[cfg(target_os = "linux")]
    outgoing_traffic::run(outgoing_traffic::connect::main);
}
