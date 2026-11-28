//! The `resolve` program, see [`layer_linux_app_remote_files::checks::resolve`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_remote_files::checks::resolve::main();
}
