//! The `restarted-connect-to-own-listener` program, see
//! [`layer_linux_app_incoming::restarted_connect_to_own_listener`].

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    layer_linux_app_incoming::restarted_connect_to_own_listener::main()?;

    Ok(())
}
