//! The `accept-remote-connection` program, see [`incoming_traffic::accept_remote_connection`].

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    incoming_traffic::accept_remote_connection::main()?;
    Ok(())
}
