//! The `changes` program, see [`layer_linux_app_remote_files::checks::changes`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_remote_files::checks::changes::main();
}
