//! The `pread` program, see [`layer_linux_app_remote_files::checks::pread`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_remote_files::checks::pread::main();
}
