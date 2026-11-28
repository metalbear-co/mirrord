//! The `stat` program, see [`layer_linux_app_remote_files::checks::stat`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_remote_files::checks::stat::main();
}
