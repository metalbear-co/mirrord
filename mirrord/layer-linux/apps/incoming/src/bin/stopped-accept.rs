//! The `stopped-accept` program, see [`layer_linux_app_incoming::stopped_accept`].

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    layer_linux_app_incoming::stopped_accept::main()?;

    Ok(())
}
