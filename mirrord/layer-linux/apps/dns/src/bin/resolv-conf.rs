//! The `resolv-conf` program, see [`layer_linux_app_dns::resolv_conf`].

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    layer_linux_app_dns::resolv_conf::main()?;

    Ok(())
}
