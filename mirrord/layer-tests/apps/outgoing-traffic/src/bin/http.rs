//! The `http` program, see [`outgoing_traffic::http`].

fn main() {
    #[cfg(target_os = "linux")]
    outgoing_traffic::run(outgoing_traffic::http::main);
}
