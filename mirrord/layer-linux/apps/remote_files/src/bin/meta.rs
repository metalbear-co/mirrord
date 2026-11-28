//! The `meta` program, see [`layer_linux_app_remote_files::checks::meta`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_remote_files::checks::meta::main();
}
