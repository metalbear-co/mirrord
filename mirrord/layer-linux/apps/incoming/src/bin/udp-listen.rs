//! The `udp-listen` program, see [`layer_linux_app_incoming::udp_listen`].

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    layer_linux_app_incoming::udp_listen::main()?;

    Ok(())
}
