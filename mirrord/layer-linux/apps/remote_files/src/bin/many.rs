//! The `many` program, see [`layer_linux_app_remote_files::checks::many`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_remote_files::checks::many::main();
}
