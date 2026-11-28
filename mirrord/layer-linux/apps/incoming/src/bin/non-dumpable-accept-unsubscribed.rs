//! The `non-dumpable-accept-unsubscribed` program, see
//! [`layer_linux_app_incoming::non_dumpable_accept_unsubscribed`].

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    layer_linux_app_incoming::non_dumpable_accept_unsubscribed::main()?;

    Ok(())
}
