//! The `read-access` program, see [`layer_linux_app_remote_files::checks::read_access`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_remote_files::checks::read_access::main();
}
