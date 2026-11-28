//! The `accept-timeout` program, see [`layer_linux_app_incoming::accept_timeout`].

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    layer_linux_app_incoming::accept_timeout::main()?;

    Ok(())
}
