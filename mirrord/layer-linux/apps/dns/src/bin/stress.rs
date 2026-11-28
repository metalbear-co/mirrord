//! The `stress` program, see [`layer_linux_app_dns::stress`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_dns::stress::main();
}
