//! The `disconnect-in-a-skipped-process` program, see [`layer_linux_app_outgoing::disconnect_in_a_skipped_process`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_outgoing::run(layer_linux_app_outgoing::disconnect_in_a_skipped_process::main);
}
