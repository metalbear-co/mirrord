//! The `cat` program, see [`layer_linux_app_basic::cat`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_basic::cat::main();
}
