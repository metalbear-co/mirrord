//! The `accept-own-connection` program, see [`incoming_traffic::accept_own_connection`].

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    incoming_traffic::accept_own_connection::main()?;
    Ok(())
}
