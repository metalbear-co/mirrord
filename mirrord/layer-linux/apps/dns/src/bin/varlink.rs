//! The `varlink` program, see [`layer_linux_app_dns::varlink`].

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    layer_linux_app_dns::varlink::main()?;

    Ok(())
}
