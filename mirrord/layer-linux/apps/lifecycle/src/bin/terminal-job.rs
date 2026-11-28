//! The `terminal-job` program, see [`layer_linux_app_lifecycle::terminal_job`].

fn main() {
    #[cfg(target_os = "linux")]
    layer_linux_app_lifecycle::terminal_job::main();
}
