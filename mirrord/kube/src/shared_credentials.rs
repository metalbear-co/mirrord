//! Routes this process's kube clients through mirrord's credential shim, when its run shares one
//! kube credential across its processes (`experimental.share_kube_credentials`).
//!
//! Every mirrord process that talks to the cluster builds its own kube client, and each runs the
//! kubeconfig's exec credential helper (for example `kubelogin`) for its first token. Under the
//! flag, the process the user started runs the helper once and keeps the token in a file only the
//! user can read; mirrord's own child processes read it from there.
//!
//! Both sides get there the same way: [`route_through_shim`] swaps the kubeconfig's `exec`
//! command for a hidden `mirrord` subcommand, the shim, with the real helper after `--`. kube runs
//! the shim like any helper, its refresh included. The file's path goes on the shim's command
//! line, never in an environment variable, since the environment of a service's `mirrord exec`
//! reaches the user's application.
//!
//! The file, its format and the shim itself belong to the CLI (`mirrord/cli/src/kube_credentials.rs`).
//! This module only rewrites configs, and builds the client that refreshes the file.

use std::{
    collections::BTreeMap,
    fmt,
    path::{Path, PathBuf},
    str::FromStr,
    sync::{LazyLock, Mutex, OnceLock, PoisonError},
};

use kube::{Client, Config};
use sha2::{Digest, Sha256};

use crate::error::{KubeApiError, Result};

/// The hidden `mirrord` subcommand that kube runs instead of the kubeconfig's helper.
pub const SHIM_SUBCOMMAND: &str = "kube-credential";

/// The option of the shim, `mirrord exec` and `mirrord intproxy` that names the run's credential
/// file.
pub const FILE_OPTION: &str = "kube-credentials";

/// The option of the shim that names the [`config_hash`] of the config kube wants a token for.
pub const CONFIG_HASH_OPTION: &str = "config-hash";

/// The option of the shim and of `mirrord intproxy` that says what they do with the file.
pub const MODE_OPTION: &str = "kube-credentials-mode";

/// What a process does with its run's credential file, and what its shim does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShimMode {
    /// Hands down the file's token, or else runs the real helper, as today. Every process the
    /// owner starts reads.
    Read,
    /// Hands down the file's token, or else runs the real helper and saves its token in the file.
    /// Only the process that owns the file: the one the user started, or the internal proxy it
    /// hands the file to.
    Own,
    /// Runs the real helper and saves its token, whatever the file holds: the owner's refresh.
    Refresh,
}

impl ShimMode {
    pub const fn as_arg(self) -> &'static str {
        match self {
            ShimMode::Read => "read",
            ShimMode::Own => "own",
            ShimMode::Refresh => "refresh",
        }
    }
}

impl fmt::Display for ShimMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_arg())
    }
}

/// A shim mode that isn't one of [`ShimMode::as_arg`].
#[derive(Debug, thiserror::Error)]
#[error("unknown kube credential mode `{0}`, expected `read`, `own` or `refresh`")]
pub struct UnknownShimMode(String);

impl FromStr for ShimMode {
    type Err = UnknownShimMode;

    fn from_str(mode: &str) -> std::result::Result<Self, Self::Err> {
        [ShimMode::Read, ShimMode::Own, ShimMode::Refresh]
            .into_iter()
            .find(|known| known.as_arg() == mode)
            .ok_or_else(|| UnknownShimMode(mode.to_owned()))
    }
}

/// This process's run's credential file, and what this process does with it.
struct SharedFile {
    /// This executable, which the swapped `exec` runs as the shim.
    program: PathBuf,
    file: PathBuf,
    mode: ShimMode,
}

static SHARED: OnceLock<SharedFile> = OnceLock::new();

/// The configs this process routed through the shim as the file's owner, by [`config_hash`],
/// before the swap. The owner refreshes the file's token for each.
static OWNED: LazyLock<Mutex<BTreeMap<String, Config>>> = LazyLock::new(Default::default);

/// Routes every kube config this process creates from now on through the shim, reading or
/// owning `file`.
///
/// Once per process: a second call fails with [`KubeApiError::CredentialsAlreadyShared`].
pub fn share_through(file: PathBuf, mode: ShimMode) -> Result<()> {
    let program = std::env::current_exe().map_err(KubeApiError::CredentialShimPath)?;
    SHARED
        .set(SharedFile {
            program,
            file,
            mode,
        })
        .map_err(|_| KubeApiError::CredentialsAlreadyShared)
}

/// The file this process shares credentials through, and its mode, if it does.
pub fn shared_file() -> Option<(&'static Path, ShimMode)> {
    SHARED
        .get()
        .map(|shared| (shared.file.as_path(), shared.mode))
}

/// Says which cluster and login a credential belongs to: the cluster's URL and the whole
/// kubeconfig user, its helper's command, arguments and environment included.
///
/// Every process of a run reads the same kubeconfig and context, so they agree on it. A token is
/// handed down only to a config with the same hash.
pub fn config_hash(config: &Config) -> Result<String> {
    let identity = serde_json::to_vec(&(config.cluster_url.to_string(), &config.auth_info))
        .map_err(KubeApiError::CredentialConfigHash)?;
    Ok(hex::encode(Sha256::digest(identity)))
}

/// Swaps `config`'s exec helper for the shim, if this process shares credentials. A config
/// without an exec helper is left as is.
///
/// Called on every config read from the kubeconfig, so each kube client this process builds runs
/// the shim.
pub(crate) fn route_through_shim(config: &mut Config) -> Result<()> {
    let Some(shared) = SHARED.get() else {
        return Ok(());
    };
    if config.auth_info.exec.is_none() {
        return Ok(());
    }

    if shared.mode == ShimMode::Own {
        let hash = config_hash(config)?;
        OWNED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(hash, config.clone());
    }
    *config = shim_config(config, &shared.program, &shared.file, shared.mode)?;
    Ok(())
}

/// The configs this process owns the credential of, by [`config_hash`], as the kubeconfig gave
/// them.
pub fn owned_configs() -> Vec<(String, Config)> {
    OWNED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .map(|(hash, config)| (hash.clone(), config.clone()))
        .collect()
}

/// Runs the real helper of `config`, one of [`owned_configs`], through the shim in
/// [`ShimMode::Refresh`], which saves the new token in the file.
///
/// kube runs the helper when a client is built, so this builds one and drops it. Blocks while
/// the helper runs.
pub fn refresh(config: &Config) -> Result<()> {
    let shared = SHARED.get().ok_or(KubeApiError::CredentialsNotShared)?;
    let refresh = shim_config(config, &shared.program, &shared.file, ShimMode::Refresh)?;
    Client::try_from(refresh)?;
    Ok(())
}

/// `config` with its exec helper swapped for the shim, in `mode`.
///
/// Everything else about the helper stays: kube still sets its environment, its API version and
/// its interactive mode on the shim, and the shim's own child, the real helper, inherits them.
fn shim_config(config: &Config, program: &Path, file: &Path, mode: ShimMode) -> Result<Config> {
    let hash = config_hash(config)?;
    let mut routed = config.clone();
    let Some(exec) = routed.auth_info.exec.as_mut() else {
        return Ok(routed);
    };
    let Some(helper) = exec.command.take() else {
        // kube reports the missing command itself.
        return Ok(routed);
    };

    let mut args = vec![
        SHIM_SUBCOMMAND.to_owned(),
        format!("--{FILE_OPTION}"),
        file.display().to_string(),
        format!("--{CONFIG_HASH_OPTION}"),
        hash,
        format!("--{MODE_OPTION}"),
        mode.as_arg().to_owned(),
        "--".to_owned(),
        helper,
    ];
    args.extend(exec.args.take().unwrap_or_default());

    exec.command = Some(program.display().to_string());
    exec.args = Some(args);
    Ok(routed)
}

#[cfg(test)]
mod tests {
    use kube::config::ExecConfig;

    use super::*;

    fn config_with_helper(command: &str, args: &[&str]) -> Config {
        let mut config = Config::new("http://127.0.0.1:1".parse().expect("a valid test URL"));
        config.auth_info.exec = Some(ExecConfig {
            api_version: Some("client.authentication.k8s.io/v1".to_owned()),
            command: Some(command.to_owned()),
            args: Some(args.iter().map(|arg| (*arg).to_owned()).collect()),
            ..Default::default()
        });
        config
    }

    /// The shim gets the file, the config's hash and its mode, and runs the real helper with its
    /// own arguments, in order, after `--`.
    #[test]
    fn the_shim_carries_the_real_helper_after_its_own_options() {
        let config = config_with_helper("kubelogin", &["get-token", "--login", "azurecli"]);
        let hash = config_hash(&config).expect("the config hashes");
        let routed = shim_config(
            &config,
            Path::new("mirrord"),
            Path::new("credentials.json"),
            ShimMode::Read,
        )
        .expect("the config routes");

        let exec = routed.auth_info.exec.expect("the shim is an exec helper");
        assert_eq!(exec.command.as_deref(), Some("mirrord"));
        assert_eq!(
            exec.args.expect("the shim has arguments"),
            [
                SHIM_SUBCOMMAND,
                "--kube-credentials",
                "credentials.json",
                "--config-hash",
                &hash,
                "--kube-credentials-mode",
                "read",
                "--",
                "kubelogin",
                "get-token",
                "--login",
                "azurecli",
            ],
            "the shim must be able to run the real helper exactly as kube would have"
        );
        assert_eq!(
            exec.api_version.as_deref(),
            Some("client.authentication.k8s.io/v1"),
            "kube still asks for the helper's API version"
        );
    }

    /// One difference between two configs that must not share a token.
    enum Change {
        /// Another cluster, as another context can pick.
        Cluster,
        /// Another argument to the same helper, such as another `--server-id`.
        HelperArgument,
        /// Another helper.
        HelperCommand,
    }

    #[rstest::rstest]
    #[case::cluster(Change::Cluster)]
    #[case::helper_argument(Change::HelperArgument)]
    #[case::helper_command(Change::HelperCommand)]
    fn a_config_for_another_cluster_or_login_hashes_differently(#[case] change: Change) {
        let base = config_with_helper("kubelogin", &["get-token"]);
        let mut changed = base.clone();
        match change {
            Change::Cluster => {
                changed.cluster_url = "http://127.0.0.2:1".parse().expect("a valid test URL")
            }
            Change::HelperArgument => changed = config_with_helper("kubelogin", &["other"]),
            Change::HelperCommand => changed = config_with_helper("other", &["get-token"]),
        }

        assert_ne!(
            config_hash(&base).expect("the base config hashes"),
            config_hash(&changed).expect("the changed config hashes"),
            "a token for one cluster or login must never be handed to another"
        );
    }
}
