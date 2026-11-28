//! The `close-listener` program, see [`layer_linux_app_incoming::close_listener`].

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    layer_linux_app_incoming::close_listener::main()?;

    Ok(())
}
