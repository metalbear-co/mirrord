//! The `copy` program, see [`layer_linux_app_remote_files::checks::copy`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_remote_files::checks::copy::main();
}
