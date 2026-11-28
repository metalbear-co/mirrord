//! The `listeners-again-and-again` program, see
//! [`layer_linux_app_incoming::listeners_again_and_again`].

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    layer_linux_app_incoming::listeners_again_and_again::main()?;

    Ok(())
}
