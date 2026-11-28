//! The `interrupted-accept` program, see [`layer_linux_app_incoming::interrupted_accept`].

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    layer_linux_app_incoming::interrupted_accept::main()?;

    Ok(())
}
