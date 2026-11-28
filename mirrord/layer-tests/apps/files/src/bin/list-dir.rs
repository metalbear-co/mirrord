//! The `list-dir` program, see [`layer_tests_app_files::list_dir`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_tests_app_files::list_dir::main();
}
