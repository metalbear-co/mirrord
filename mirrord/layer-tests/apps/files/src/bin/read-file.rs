//! The `read-file` program, see [`layer_tests_app_files::read_file`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_tests_app_files::read_file::main();
}
