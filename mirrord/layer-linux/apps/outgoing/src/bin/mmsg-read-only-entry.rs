//! The `mmsg-read-only-entry` program, see [`layer_linux_app_outgoing::mmsg_read_only_entry`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_outgoing::run(layer_linux_app_outgoing::mmsg_read_only_entry::main);
}
