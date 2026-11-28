//! The `accept-threads` program, see [`layer_linux_app_incoming::accept_threads`].

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    layer_linux_app_incoming::accept_threads::main()?;

    Ok(())
}
