//! The `addresses` program, see [`layer_tests_app_dns::addresses`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_tests_app_dns::addresses::main();
}
