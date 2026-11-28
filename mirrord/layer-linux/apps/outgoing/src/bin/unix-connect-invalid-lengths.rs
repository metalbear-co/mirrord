//! The `unix-connect-invalid-lengths` program, see
//! [`layer_linux_app_outgoing::unix_connect_invalid_lengths`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_outgoing::run(layer_linux_app_outgoing::unix_connect_invalid_lengths::main);
}
