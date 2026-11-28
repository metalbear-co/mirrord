//! The `resolve` program, see [`layer_tests_app_dns::resolve`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_tests_app_dns::resolve::main();
}
