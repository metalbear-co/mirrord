//! The `special` program, see [`layer_linux_app_remote_files::checks::special`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_remote_files::checks::special::main();
}
