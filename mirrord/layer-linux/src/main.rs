//! `mirrord-layer-linux`, the seccomp layer's roles in a binary of their own, which `mirrord
//! container` makes the entrypoint of the user's container under `experimental.seccomp_layer`.
//!
//! The CLI's image builds it against musl, statically, so that it runs in any image, even one
//! without glibc, like `scratch` or Alpine, where the CLI itself, which links glibc dynamically,
//! can't run.
//!
//! With `MIRRORD_SECCOMP_LAYER_ENTRYPOINT` set, it runs the command in its arguments under the
//! wrapper. Otherwise it runs the role that its arguments name, which is the supervisor when the
//! wrapper starts it.
//!
//! Bazel builds it only for Linux, but Cargo builds every binary of the workspace on every
//! platform, where this one does nothing.

#[cfg(target_os = "linux")]
use entrypoint::main;

#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
mod entrypoint {
    use std::{convert::Infallible, ffi::OsString, process::ExitCode};

    use anyhow::{Context, bail};
    use clap::Parser;
    use itertools::Itertools;
    use mirrord_config::{LayerConfig, MIRRORD_SECCOMP_LAYER_ENTRYPOINT};
    use mirrord_layer_linux::Role;

    /// The seccomp layer's roles. Only `mirrord container` runs this, as the entrypoint of a
    /// container under `experimental.seccomp_layer`.
    #[derive(Parser)]
    struct Roles {
        #[command(subcommand)]
        role: Role,
    }

    pub fn main() -> ExitCode {
        let Err(error) = run();
        eprintln!("mirrord: {error:#}");
        // The probe's error names the failed step, and its hint, which isn't in the error chain,
        // says what the machine usually lacks.
        if let Some(hint) = error
            .downcast_ref::<mirrord_layer_linux::ProbeError>()
            .and_then(mirrord_layer_linux::ProbeError::hint)
        {
            eprintln!("{hint}");
        }

        ExitCode::FAILURE
    }

    /// Runs the role that the environment and the arguments select. The role exits with the
    /// program's exit status, so this returns only an error from before the program runs.
    fn run() -> anyhow::Result<Infallible> {
        if std::env::var_os(MIRRORD_SECCOMP_LAYER_ENTRYPOINT).is_none() {
            Roles::parse().role.run(&[])
        }

        // SAFETY: the process has a single thread.
        unsafe { std::env::remove_var(MIRRORD_SECCOMP_LAYER_ENTRYPOINT) };

        // The arguments are the container's command, whose options, like `--help`, clap would take
        // for its own.
        let command: Vec<OsString> = std::env::args_os().skip(1).collect();
        if command.is_empty() {
            bail!(
                "under `experimental.seccomp_layer`, the program's command must follow the \
                 container's image"
            );
        }

        mirrord_layer_linux::probe()
            .context("this container can't run programs under the seccomp layer")?;

        // The `LD_PRELOAD` layer unsets the variables of `feature.env.unset` in the program, and
        // the container runtime can't unset the variables of the image. An invalid configuration
        // is left to the supervisor, which reports it.
        let unset = std::env::var(LayerConfig::RESOLVED_CONFIG_ENV)
            .ok()
            .and_then(|encoded| LayerConfig::decode(&encoded).ok())
            .and_then(|config| config.feature.env.unset)
            .map(Vec::from)
            .unwrap_or_default();
        // SAFETY: the process has a single thread.
        unsafe { mirrord_layer_lib::env::unset_variables(&unset) };

        // The wrapper takes the variables that the dynamic loader reads under their hidden names,
        // as the CLI passes them. Every old name is removed before any new name is set, because a
        // new name can be the old name of another variable.
        let hidden = std::env::vars_os()
            .filter_map(|(name, value)| {
                let hidden_name = mirrord_layer_linux::hidden_loader_variable(&name)?;
                Some((name, hidden_name, value))
            })
            .collect_vec();
        for (name, _, _) in &hidden {
            // SAFETY: the process has a single thread.
            unsafe { std::env::remove_var(name) };
        }
        for (_, hidden_name, value) in hidden {
            // SAFETY: the process has a single thread.
            unsafe { std::env::set_var(hidden_name, value) };
        }

        // The supervisor looks the command up in the image's `PATH`, as the container runtime does,
        // and the program keeps the `argv[0]` of the command.
        mirrord_layer_linux::wrapper_main(&[], None, None, command)
    }
}
