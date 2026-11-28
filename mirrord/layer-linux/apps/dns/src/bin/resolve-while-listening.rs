//! The `resolve-while-listening` program, see [`layer_linux_app_dns::resolve_while_listening`].

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    layer_linux_app_dns::resolve_while_listening::main()?;

    Ok(())
}
