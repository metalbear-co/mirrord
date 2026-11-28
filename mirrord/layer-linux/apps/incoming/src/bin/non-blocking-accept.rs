//! The `non-blocking-accept` program, see [`layer_linux_app_incoming::non_blocking_accept`].

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    layer_linux_app_incoming::non_blocking_accept::main()?;

    Ok(())
}
