//! The `share-write` program, see [`layer_linux_app_remote_files::checks::share_write`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_remote_files::checks::share_write::main();
}
