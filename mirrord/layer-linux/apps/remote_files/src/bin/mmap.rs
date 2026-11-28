//! The `mmap` program, see [`layer_linux_app_remote_files::checks::mmap`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_remote_files::checks::mmap::main();
}
