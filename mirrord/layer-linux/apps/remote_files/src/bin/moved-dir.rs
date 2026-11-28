//! The `moved-dir` program, see [`layer_linux_app_remote_files::checks::moved_dir`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_remote_files::checks::moved_dir::main();
}
