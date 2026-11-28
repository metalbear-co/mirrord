//! The `resolv-conf-paths` program, see [`layer_linux_app_dns::resolv_conf_paths`].

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    layer_linux_app_dns::resolv_conf_paths::main()?;

    Ok(())
}
