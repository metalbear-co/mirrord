//! The `query` program, see [`layer_linux_app_dns::query`].

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    layer_linux_app_dns::query::main()?;

    Ok(())
}
