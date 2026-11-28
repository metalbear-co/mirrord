//! The `bind-to-own-listener-address` program, see
//! [`incoming_traffic::bind_to_own_listener_address`].

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    incoming_traffic::bind_to_own_listener_address::main()?;
    Ok(())
}
