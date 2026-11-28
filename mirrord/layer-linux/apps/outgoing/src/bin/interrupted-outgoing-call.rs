//! The `interrupted-outgoing-call` program, see [`layer_linux_app_outgoing::interrupted_outgoing_call`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_outgoing::run(layer_linux_app_outgoing::interrupted_outgoing_call::main);
}
