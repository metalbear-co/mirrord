//! The `undelivered-wakes-one-accept` program, see
//! [`layer_linux_app_incoming::undelivered_wakes_one_accept`].

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    layer_linux_app_incoming::undelivered_wakes_one_accept::main()?;

    Ok(())
}
