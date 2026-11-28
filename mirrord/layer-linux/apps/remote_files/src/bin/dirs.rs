//! The `dirs` program, see [`layer_linux_app_remote_files::checks::dirs`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_remote_files::checks::dirs::main();
}
