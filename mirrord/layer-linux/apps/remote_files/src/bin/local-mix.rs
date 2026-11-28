//! The `local-mix` program, see [`layer_linux_app_remote_files::checks::local_mix`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_remote_files::checks::local_mix::main();
}
