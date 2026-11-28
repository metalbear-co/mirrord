//! The `undelivered-to-skipped-process` program, see
//! [`layer_linux_app_incoming::undelivered_to_skipped_process`].

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    layer_linux_app_incoming::undelivered_to_skipped_process::main()?;

    Ok(())
}
