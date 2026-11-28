//! The `reuseport-listeners` program, see [`layer_linux_app_incoming::reuseport_listeners`].

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    layer_linux_app_incoming::reuseport_listeners::main()?;

    Ok(())
}
