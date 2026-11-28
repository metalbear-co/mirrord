//! The `invalid-address-length` program, see [`layer_linux_app_incoming::invalid_address_length`].

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    layer_linux_app_incoming::invalid_address_length::main()?;

    Ok(())
}
