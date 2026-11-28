//! The `connect-to-own-listener` program, see [`incoming_traffic::connect_to_own_listener`].

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    incoming_traffic::connect_to_own_listener::main()?;
    Ok(())
}
