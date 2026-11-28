//! The `late-listen` program, see [`layer_linux_app_incoming::late_listen`].

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    layer_linux_app_incoming::late_listen::main()?;

    Ok(())
}
