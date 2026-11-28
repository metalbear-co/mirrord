//! The `read-vectors` program, see [`layer_linux_app_remote_files::checks::read_vectors`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_remote_files::checks::read_vectors::main();
}
