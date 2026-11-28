//! The `unix-stream` program, see [`outgoing_traffic::unix_stream`].

fn main() {
    #[cfg(target_os = "linux")]
    outgoing_traffic::run(outgoing_traffic::unix_stream::main);
}
