//! The `hostname` program, see [`layer_linux_app_basic::hostname`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_basic::hostname::main();
}
