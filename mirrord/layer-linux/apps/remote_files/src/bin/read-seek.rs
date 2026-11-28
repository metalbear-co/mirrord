//! The `read-seek` program, see [`layer_linux_app_remote_files::checks::read_seek`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_remote_files::checks::read_seek::main();
}
