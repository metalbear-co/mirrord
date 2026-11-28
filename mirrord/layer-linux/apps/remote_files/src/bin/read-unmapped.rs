//! The `read-unmapped` program, see [`layer_linux_app_remote_files::checks::read_unmapped`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_remote_files::checks::read_unmapped::main();
}
