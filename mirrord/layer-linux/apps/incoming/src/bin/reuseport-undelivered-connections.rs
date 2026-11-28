//! The `reuseport-undelivered-connections` program, see
//! [`layer_linux_app_incoming::reuseport_undelivered_connections`].

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    layer_linux_app_incoming::reuseport_undelivered_connections::main()?;

    Ok(())
}
