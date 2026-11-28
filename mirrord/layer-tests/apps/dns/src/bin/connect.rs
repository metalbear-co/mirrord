//! The `connect` program, see [`layer_tests_app_dns::connect`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_tests_app_dns::connect::main();
}
