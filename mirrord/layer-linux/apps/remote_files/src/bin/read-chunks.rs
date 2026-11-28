//! The `read-chunks` program, see [`layer_linux_app_remote_files::checks::read_chunks`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_remote_files::checks::read_chunks::main();
}
