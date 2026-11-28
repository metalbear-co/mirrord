//! The `accept-without-descriptors` program, see
//! [`layer_linux_app_incoming::accept_without_descriptors`].

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    layer_linux_app_incoming::accept_without_descriptors::main()?;

    Ok(())
}
