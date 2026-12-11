//! `experimental.share_kube_credentials`: one run of the kubeconfig's credential helper per
//! `mirrord exec` or `mirrord up` run, instead of one in each of its processes.
//!
//! What each process of a run does with the run's credential file:
//!
//! | Process | Its shim | The file |
//! |---|---|---|
//! | `mirrord up` | [`ShimMode::Own`] | creates it, saves its token, refreshes it, removes it |
//! | a `mirrord exec` the user ran | [`ShimMode::Own`] | creates it, saves its token, hands it to its internal proxy |
//! | that internal proxy | [`ShimMode::Own`] | refreshes it, removes it |
//! | each `mirrord up` service's `mirrord exec`, and its internal proxy | [`ShimMode::Read`] | only reads it |
//!
//! The internal proxy takes the file over from `mirrord exec` because on Linux and macOS `exec`
//! replaces itself with the user's program, so nothing of it is left to refresh or remove it.
//! Who owns the file is recorded in it, so the `exec` CLI knows not to remove it.
//!
//! [`mirrord_kube::shared_credentials`] swaps the kubeconfig's helper for the shim. This module
//! owns the rest: the file, the shim ([`shim`]), the refresh (`keep_fresh`) and the cleanup.
//!
//! Whatever goes wrong, the shim runs the real helper, as mirrord does without the flag: a broken
//! file can cost time, never a wrong credential.

use std::{
    collections::{BTreeMap, HashMap},
    ffi::OsString,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Output, Stdio},
    time::Duration,
};

use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use clap::Args;
use mirrord_command::resolve_command;
use mirrord_config::LayerConfig;
use mirrord_kube::{
    error::KubeApiError,
    shared_credentials::{
        CONFIG_HASH_OPTION, FILE_OPTION, MODE_OPTION, ShimMode, owned_configs, refresh,
        share_through,
    },
};
use mirrord_up::SubprocessCfg;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{
    data::{create_owner_only_parent, default_path, update_owner_only_at_path},
    util::is_pid_alive,
};

/// The folder of this user's runs' credential folders, under `~/.mirrord`.
const RUNS_FOLDER: &str = "kube-credentials";

/// The credential file, in its run's folder.
const FILE_NAME: &str = "credentials.json";

/// A token with less left than this is never handed down, and the shim runs the real helper
/// instead.
///
/// kube runs its helper again for every request once its token has under a minute left, so a
/// token handed down close to that would make every child run the shim on every request.
const HAND_DOWN_MIN: TimeDelta = TimeDelta::minutes(5);

/// The owner refreshes a token when it has this much left, well before [`HAND_DOWN_MIN`].
const REFRESH_AHEAD: TimeDelta = TimeDelta::minutes(10);

/// The owner refreshes one config's token at most once in this long, so a helper whose tokens
/// never last past [`REFRESH_AHEAD`] isn't run in a loop.
const MIN_REFRESH_GAP: TimeDelta = TimeDelta::minutes(1);

/// How long [`keep_fresh`] sleeps at most, so it soon notices the configs this process routes
/// after it starts, such as the first one. Each wake reads one small file.
const REFRESH_POLL: Duration = Duration::from_secs(5);

#[derive(Debug, Error)]
pub(crate) enum KubeCredentialsError {
    #[error("failed to create the kube credential folder {path}")]
    CreateFolder {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("failed to write the kube credential file {path}")]
    WriteFile {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("failed to share the kube credential file")]
    Share(#[from] KubeApiError),
}

/// The arguments kube runs the shim with, in place of the kubeconfig's helper.
#[derive(Args, Debug)]
pub(crate) struct KubeCredentialArgs {
    /// The run's credential file.
    #[arg(long = FILE_OPTION)]
    pub(crate) file: PathBuf,

    /// The `mirrord_kube::shared_credentials::config_hash` of the config whose token kube wants.
    #[arg(long = CONFIG_HASH_OPTION)]
    pub(crate) config_hash: String,

    /// What the shim does with the file.
    #[arg(long = MODE_OPTION)]
    pub(crate) mode: ShimMode,

    /// The kubeconfig's real helper and its arguments.
    #[arg(last = true, required = true)]
    pub(crate) helper: Vec<OsString>,
}

/// The run's credential file.
#[derive(Default, Serialize, Deserialize)]
struct CredentialFile {
    /// The process that refreshes and removes the file. `0` when unknown.
    #[serde(default)]
    owner_pid: u32,

    /// The token of each config the owner ran the real helper for, by
    /// `mirrord_kube::shared_credentials::config_hash`.
    #[serde(default)]
    credentials: BTreeMap<String, SharedCredential>,
}

impl CredentialFile {
    fn read(path: &Path) -> Result<Self, NotHandedDown> {
        let contents = fs::read(path).map_err(NotHandedDown::Unreadable)?;
        serde_json::from_slice(&contents).map_err(NotHandedDown::Malformed)
    }
}

/// What the helper returned that can be handed down: its token and when it expires. Never a
/// refresh token, nor anything else the helper printed.
///
/// No `Debug`: it holds a token.
#[derive(Clone, Serialize, Deserialize)]
struct SharedCredential {
    api_version: Option<String>,
    token: String,
    /// `None` for a helper that gives no expiry. kube keeps such a token for good, in every
    /// process, so it's handed down as it is.
    expires_at: Option<DateTime<Utc>>,
}

impl SharedCredential {
    fn lasts_past(&self, deadline: DateTime<Utc>) -> bool {
        self.expires_at
            .is_none_or(|expires_at| expires_at > deadline)
    }
}

/// Why the shim runs the real helper instead of handing down the file's token.
#[derive(Debug, Error)]
enum NotHandedDown {
    #[error("the credential file can't be read")]
    Unreadable(#[source] io::Error),

    #[error("the credential file isn't valid")]
    Malformed(#[source] serde_json::Error),

    #[error("the credential file has no token for this kubeconfig")]
    OtherConfig,

    #[error("the token expires at {expires_at}, too soon to hand down")]
    ExpiresTooSoon { expires_at: DateTime<Utc> },
}

/// Why the helper's answer isn't saved for the others.
#[derive(Debug, Error)]
enum NotSaved {
    #[error("the helper's output isn't a JSON `ExecCredential`")]
    Malformed(#[source] serde_json::Error),

    #[error("the helper returned no token")]
    NoToken,

    #[error("the helper returned a client certificate, which isn't shared")]
    ClientCertificate,

    #[error("the helper's expiry `{expiration}` isn't a valid timestamp")]
    BadExpiry {
        expiration: String,
        #[source]
        source: chrono::ParseError,
    },

    #[error("the token expires at {expires_at}, too soon to hand down")]
    ExpiresTooSoon { expires_at: DateTime<Utc> },
}

/// The parts of a helper's `ExecCredential` the shim reads.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HelperCredential {
    api_version: Option<String>,
    status: Option<HelperStatus>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HelperStatus {
    token: Option<String>,
    expiration_timestamp: Option<String>,
    client_certificate_data: Option<String>,
    client_key_data: Option<String>,
}

/// The `ExecCredential` the shim prints for kube, as the real helper would.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HandedDown<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    api_version: Option<&'a str>,
    kind: &'static str,
    status: HandedDownStatus<'a>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HandedDownStatus<'a> {
    token: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    expiration_timestamp: Option<String>,
}

impl<'a> From<&'a SharedCredential> for HandedDown<'a> {
    fn from(credential: &'a SharedCredential) -> Self {
        Self {
            api_version: credential.api_version.as_deref(),
            kind: "ExecCredential",
            status: HandedDownStatus {
                token: &credential.token,
                expiration_timestamp: credential
                    .expires_at
                    .map(|expires_at| expires_at.to_rfc3339_opts(SecondsFormat::Secs, true)),
            },
        }
    }
}

/// The file's token for `config_hash`, if it lasts past [`HAND_DOWN_MIN`] from `now`.
fn handed_down(
    file: &Path,
    config_hash: &str,
    now: DateTime<Utc>,
) -> Result<SharedCredential, NotHandedDown> {
    let credential = CredentialFile::read(file)?
        .credentials
        .remove(config_hash)
        .ok_or(NotHandedDown::OtherConfig)?;
    match credential.expires_at {
        Some(expires_at) if !credential.lasts_past(now + HAND_DOWN_MIN) => {
            Err(NotHandedDown::ExpiresTooSoon { expires_at })
        }
        _ => Ok(credential),
    }
}

/// What of the helper's `stdout` to save for the others, if it lasts past [`HAND_DOWN_MIN`] from
/// `now`.
fn to_save(stdout: &[u8], now: DateTime<Utc>) -> Result<SharedCredential, NotSaved> {
    let HelperCredential {
        api_version,
        status,
    } = serde_json::from_slice(stdout).map_err(NotSaved::Malformed)?;
    let HelperStatus {
        token,
        expiration_timestamp,
        client_certificate_data,
        client_key_data,
    } = status.ok_or(NotSaved::NoToken)?;
    if client_certificate_data.is_some() || client_key_data.is_some() {
        return Err(NotSaved::ClientCertificate);
    }
    let token = token.ok_or(NotSaved::NoToken)?;
    let expires_at = expiration_timestamp
        .map(|expiration| {
            DateTime::parse_from_rfc3339(&expiration)
                .map(|expires_at| expires_at.to_utc())
                .map_err(|source| NotSaved::BadExpiry { expiration, source })
        })
        .transpose()?;

    let credential = SharedCredential {
        api_version,
        token,
        expires_at,
    };
    match credential.expires_at {
        Some(expires_at) if !credential.lasts_past(now + HAND_DOWN_MIN) => {
            Err(NotSaved::ExpiresTooSoon { expires_at })
        }
        _ => Ok(credential),
    }
}

/// Saves `credential` as the token of `config_hash` in `file`. Only the file's owner, through its
/// shim, calls it.
///
/// A file whose folder is gone belongs to a run that ended, so it isn't created again.
async fn save(file: &Path, config_hash: String, credential: SharedCredential) -> io::Result<()> {
    if !file.parent().is_some_and(Path::is_dir) {
        return Ok(());
    }
    update_owner_only_at_path::<CredentialFile, io::Error>(file, move |document| {
        document.credentials.insert(config_hash, credential);
        Ok(())
    })
    .await
    .map(drop)
}

/// The shim: what kube runs in place of the kubeconfig's credential helper. Returns its exit
/// code.
///
/// Prints the file's token as an `ExecCredential`, or runs the real helper and prints its answer,
/// saving it in the file when `args.mode` owns the file. Nothing else may reach stdout: kube
/// reads it as the credential.
pub(crate) async fn shim(args: &KubeCredentialArgs) -> i32 {
    let mut stdout = io::stdout().lock();
    match run_shim(args, Utc::now(), &mut stdout).await {
        Ok(code) => code,
        Err(error) => {
            // kube shows the helper's stderr to the user, and reports the exit code.
            eprintln!("mirrord's kube credential helper failed: {error}");
            1
        }
    }
}

/// [`shim`], printing to `stdout`, at `now`.
async fn run_shim(
    args: &KubeCredentialArgs,
    now: DateTime<Utc>,
    stdout: &mut impl Write,
) -> io::Result<i32> {
    if args.mode != ShimMode::Refresh {
        match handed_down(&args.file, &args.config_hash, now) {
            Ok(credential) => {
                serde_json::to_writer(&mut *stdout, &HandedDown::from(&credential))?;
                stdout.flush()?;
                return Ok(0);
            }
            Err(reason) => {
                tracing::debug!(%reason, "running the real credential helper");
            }
        }
    }

    let output = run_helper(&args.helper)?;
    stdout.write_all(&output.stdout)?;
    stdout.flush()?;

    if output.status.success() && args.mode != ShimMode::Read {
        match to_save(&output.stdout, now) {
            Ok(credential) => save(&args.file, args.config_hash.clone(), credential).await?,
            Err(reason) => tracing::debug!(%reason, "the helper's token isn't shared"),
        }
    }
    // A helper killed by a signal has no code; kube reports any failure the same way.
    Ok(output.status.code().unwrap_or(1))
}

/// Runs the real helper as kube would have: in this process's environment, which is the one kube
/// set up for the helper, with stdin and stderr passed through for a login prompt.
fn run_helper(helper: &[OsString]) -> io::Result<Output> {
    let Some((program, args)) = helper.split_first() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "no credential helper given after `--`",
        ));
    };
    resolve_command(program)
        .args(args)
        .stdin(Stdio::inherit())
        .stderr(Stdio::inherit())
        .output()
}

/// This run's credential folder, while this process owns it. Removes the folder when dropped,
/// unless another process took it over.
pub(crate) struct CredentialFolder {
    folder: PathBuf,
    file: PathBuf,
}

impl CredentialFolder {
    /// Creates a folder for this run, readable only by this user, after removing the leftovers of
    /// runs that crashed.
    ///
    /// The folder is created new: a name already taken fails instead of sharing another run's.
    async fn create() -> Result<Self, KubeCredentialsError> {
        let runs = default_path(RUNS_FOLDER);
        remove_leftovers(&runs, Utc::now());

        let folder = runs.join(format!(
            "{}-{}",
            std::process::id(),
            hex::encode(rand::random::<[u8; 8]>())
        ));
        let create_folder = |source| KubeCredentialsError::CreateFolder {
            path: folder.clone(),
            source,
        };
        create_owner_only_parent(&folder).map_err(create_folder)?;
        fs::create_dir(&folder).map_err(create_folder)?;

        Self::own(folder.join(FILE_NAME)).await
    }

    /// Records this process as the owner of `file`.
    async fn own(file: PathBuf) -> Result<Self, KubeCredentialsError> {
        let owner_pid = std::process::id();
        update_owner_only_at_path::<CredentialFile, io::Error>(&file, move |document| {
            document.owner_pid = owner_pid;
            Ok(())
        })
        .await
        .map_err(|source| KubeCredentialsError::WriteFile {
            path: file.clone(),
            source,
        })?;
        let folder = file
            .parent()
            .expect("the credential file is always in its run's folder")
            .to_owned();
        Ok(Self { folder, file })
    }

    pub(crate) fn file(&self) -> &Path {
        &self.file
    }
}

impl Drop for CredentialFolder {
    fn drop(&mut self) {
        let owner_pid = CredentialFile::read(&self.file).map(|document| document.owner_pid);
        if owner_pid.is_ok_and(|owner_pid| owner_pid != std::process::id()) {
            return;
        }
        if let Err(error) = fs::remove_dir_all(&self.folder) {
            tracing::warn!(%error, folder = %self.folder.display(), "failed to remove the kube credential folder");
        }
    }
}

/// Removes the folders in `runs` of runs that crashed: their owner is gone, and none of their
/// tokens is still valid at `now`.
///
/// A live run's folder, or one whose owner can't be told, is never touched.
fn remove_leftovers(runs: &Path, now: DateTime<Utc>) {
    let Ok(folders) = fs::read_dir(runs) else {
        return;
    };
    for folder in folders.filter_map(Result::ok).map(|entry| entry.path()) {
        if is_leftover(&folder, now)
            && let Err(error) = fs::remove_dir_all(&folder)
        {
            tracing::debug!(%error, folder = %folder.display(), "failed to remove a leftover kube credential folder");
        }
    }
}

fn is_leftover(folder: &Path, now: DateTime<Utc>) -> bool {
    // The folder is named `<pid of the process that created it>-<random>`.
    let creator_pid = folder
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.split('-').next())
        .and_then(|pid| pid.parse::<u32>().ok());
    let document = CredentialFile::read(&folder.join(FILE_NAME)).ok();
    let owner_pid = document
        .as_ref()
        .map(|document| document.owner_pid)
        .filter(|pid| *pid != 0)
        .or(creator_pid);

    let Some(owner_pid) = owner_pid else {
        return false;
    };
    if is_pid_alive(owner_pid) {
        return false;
    }
    // Nothing refreshes a token without its owner, so one without an expiry counts as expired.
    document.is_none_or(|document| {
        document.credentials.values().all(|credential| {
            credential
                .expires_at
                .is_none_or(|expires_at| expires_at <= now)
        })
    })
}

/// For `mirrord exec`: reads the file of the `mirrord up` run that started it, or else creates
/// one when its config has the flag. The returned folder is held until the internal proxy takes
/// it over.
///
/// Sharing is best effort: on failure the session runs the helper in each process, as without the
/// flag.
pub(crate) async fn share_for_exec(
    up_file: Option<&Path>,
    config: &LayerConfig,
) -> Option<CredentialFolder> {
    let shared = match up_file {
        Some(file) => share_through(file.to_owned(), ShimMode::Read)
            .map(|()| None)
            .map_err(KubeCredentialsError::from),
        None if config.experimental.share_kube_credentials => share_as_owner().await.map(Some),
        None => Ok(None),
    };
    shared
        .inspect_err(|error| tracing::warn!(%error, "not sharing the kube credential"))
        .ok()
        .flatten()
}

/// For `mirrord up`: creates the run's file when any service's config has the flag, and keeps
/// it fresh while the returned folder is held.
pub(crate) async fn share_for_up(services: &[SubprocessCfg]) -> Option<CredentialFolder> {
    if !services
        .iter()
        .any(|service| service.config.experimental.share_kube_credentials)
    {
        return None;
    }
    let folder = share_as_owner()
        .await
        .inspect_err(|error| tracing::warn!(%error, "not sharing the kube credential"))
        .ok()?;
    tokio::spawn(keep_fresh(folder.file().to_owned()));
    Some(folder)
}

/// For the internal proxy: reads `file`, or takes it over from the `mirrord exec` that started
/// it, keeping it fresh and removing it when the returned folder is dropped.
pub(crate) async fn share_for_intproxy(file: PathBuf, mode: ShimMode) -> Option<CredentialFolder> {
    let shared = match mode {
        ShimMode::Own => {
            async {
                share_through(file.clone(), ShimMode::Own)?;
                let folder = CredentialFolder::own(file).await?;
                tokio::spawn(keep_fresh(folder.file().to_owned()));
                Ok(Some(folder))
            }
            .await
        }
        ShimMode::Read | ShimMode::Refresh => share_through(file, ShimMode::Read)
            .map(|()| None)
            .map_err(KubeCredentialsError::from),
    };
    shared
        .inspect_err(|error: &KubeCredentialsError| {
            tracing::warn!(%error, "not sharing the kube credential")
        })
        .ok()
        .flatten()
}

async fn share_as_owner() -> Result<CredentialFolder, KubeCredentialsError> {
    let folder = CredentialFolder::create().await?;
    share_through(folder.file().to_owned(), ShimMode::Own)?;
    Ok(folder)
}

/// Refreshes the token of each config this process owns, [`REFRESH_AHEAD`] before it expires.
/// Runs until the process ends.
async fn keep_fresh(file: PathBuf) {
    let mut last_refresh: HashMap<String, DateTime<Utc>> = HashMap::new();
    loop {
        let now = Utc::now();
        let credentials = CredentialFile::read(&file)
            .map(|document| document.credentials)
            .unwrap_or_default();

        let mut next = now + REFRESH_POLL;
        let mut refreshed = false;
        for (hash, config) in owned_configs() {
            let Some(expires_at) = credentials
                .get(&hash)
                .and_then(|credential| credential.expires_at)
            else {
                continue;
            };
            let due = refresh_due(expires_at, last_refresh.get(&hash).copied());
            if due > now {
                next = next.min(due);
                continue;
            }

            // A failed refresh leaves the old token, and the shim runs the real helper once it
            // gets too old to hand down.
            match tokio::task::spawn_blocking(move || refresh(&config)).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::warn!(%error, "failed to refresh the shared kube credential")
                }
                Err(error) => {
                    tracing::warn!(%error, "the shared kube credential's refresh panicked")
                }
            }
            last_refresh.insert(hash, now);
            refreshed = true;
        }

        if !refreshed {
            let sleep = (next - now).to_std().unwrap_or_default();
            tokio::time::sleep(sleep).await;
        }
    }
}

/// When to refresh a token that expires at `expires_at`, if the last refresh of its config was
/// at `last_refresh`.
fn refresh_due(expires_at: DateTime<Utc>, last_refresh: Option<DateTime<Utc>>) -> DateTime<Utc> {
    let ahead = expires_at - REFRESH_AHEAD;
    match last_refresh {
        Some(last_refresh) => ahead.max(last_refresh + MIN_REFRESH_GAP),
        None => ahead,
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use rstest::rstest;
    use serde_json::Value;

    use super::*;

    /// When the testdata's tokens expire.
    fn expires_at() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2099-01-01T00:00:00Z")
            .expect("a valid timestamp")
            .to_utc()
    }

    /// The file `name` in `src/testdata/kube_credentials`, from the test's runfiles (the BUILD
    /// file's `data`).
    fn testdata(name: &str) -> PathBuf {
        mirrord_runfiles::runfile(&format!("cli/src/testdata/kube_credentials/{name}"))
    }

    /// A fake kubeconfig helper that appends a line to `runs` each time it runs, and prints the
    /// testdata file `credential`.
    fn counting_helper(runs: &Path, credential: &str) -> Vec<OsString> {
        let mut helper: Vec<OsString> = if cfg!(windows) {
            vec![testdata("count_helper_runs.cmd").into()]
        } else {
            vec!["sh".into(), testdata("count_helper_runs.sh").into()]
        };
        helper.push(runs.into());
        helper.push(testdata(credential).into());
        helper
    }

    /// How many times the fake helper ran.
    fn helper_runs(runs: &Path) -> usize {
        match fs::read_to_string(runs) {
            Ok(lines) => lines.lines().count(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
            Err(error) => panic!("failed to read the runs file {}: {error}", runs.display()),
        }
    }

    /// The hash of the config the testdata's credential file has a token for.
    const TEST_CONFIG: &str = "test-config";

    fn shim_args(file: &Path, mode: ShimMode, helper: Vec<OsString>) -> KubeCredentialArgs {
        KubeCredentialArgs {
            file: file.to_owned(),
            config_hash: TEST_CONFIG.to_owned(),
            mode,
            helper,
        }
    }

    /// A token with long enough left is printed as the `ExecCredential` kube expects from a
    /// helper, and the real helper never runs.
    #[tokio::test]
    async fn the_shim_hands_down_a_fresh_token_as_an_exec_credential() {
        let directory = tempfile::tempdir().expect("a temp dir");
        let runs = directory.path().join("runs");
        let args = shim_args(
            &testdata("credentials.json"),
            ShimMode::Read,
            counting_helper(&runs, "helper_credential.json"),
        );

        let mut stdout = Vec::new();
        let code = run_shim(&args, expires_at() - TimeDelta::hours(1), &mut stdout)
            .await
            .expect("the shim runs");

        assert_eq!(code, 0, "handing down a token is a success");
        assert_eq!(
            helper_runs(&runs),
            0,
            "a fresh token must be handed down without running the helper"
        );
        let printed: Value = serde_json::from_slice(&stdout).expect("the shim prints JSON");
        let expected: Value =
            serde_json::from_str(include_str!("testdata/kube_credentials/handed_down.json"))
                .expect("valid testdata");
        assert_eq!(printed, expected, "kube reads this as the helper's answer");
    }

    /// Why the shim can't hand down the file's token.
    enum Unusable {
        /// No file at the path it was given.
        Missing,
        /// The file isn't a credential file.
        Malformed,
        /// The file has a token, for another kubeconfig, cluster or login.
        OtherConfig,
        /// The token expires in under [`HAND_DOWN_MIN`].
        ExpiresTooSoon,
        /// The token expired.
        Expired,
    }

    /// Whatever is wrong with the file, the shim runs the real helper and prints its answer, as
    /// mirrord does without the flag.
    #[rstest]
    #[case::missing_file(Unusable::Missing)]
    #[case::malformed_file(Unusable::Malformed)]
    #[case::another_configs_token(Unusable::OtherConfig)]
    #[case::token_expires_too_soon(Unusable::ExpiresTooSoon)]
    #[case::token_expired(Unusable::Expired)]
    #[tokio::test]
    async fn the_shim_runs_the_real_helper_when_it_cant_hand_down(#[case] unusable: Unusable) {
        let directory = tempfile::tempdir().expect("a temp dir");
        let runs = directory.path().join("runs");
        let fresh = expires_at() - TimeDelta::hours(1);
        let (file, config_hash, now) = match unusable {
            Unusable::Missing => (directory.path().join("missing.json"), TEST_CONFIG, fresh),
            Unusable::Malformed => (testdata("malformed.json"), TEST_CONFIG, fresh),
            Unusable::OtherConfig => (testdata("credentials.json"), "other-config", fresh),
            Unusable::ExpiresTooSoon => (
                testdata("credentials.json"),
                TEST_CONFIG,
                expires_at() - TimeDelta::minutes(4),
            ),
            Unusable::Expired => (
                testdata("credentials.json"),
                TEST_CONFIG,
                expires_at() + TimeDelta::minutes(1),
            ),
        };
        let mut args = shim_args(
            &file,
            ShimMode::Read,
            counting_helper(&runs, "helper_credential.json"),
        );
        args.config_hash = config_hash.to_owned();

        let mut stdout = Vec::new();
        let code = run_shim(&args, now, &mut stdout)
            .await
            .expect("the shim runs");

        assert_eq!(code, 0, "the helper's exit code is the shim's");
        assert_eq!(helper_runs(&runs), 1, "the real helper must run once");
        assert_eq!(
            stdout,
            fs::read(testdata("helper_credential.json")).expect("the testdata reads"),
            "kube must get the real helper's answer, unchanged"
        );
    }

    /// What the real helper answers the file's owner.
    enum Answer {
        /// A token that expires in an hour.
        Fresh,
        /// A token that expires in under [`HAND_DOWN_MIN`].
        ExpiresTooSoon,
        /// A token with no expiry, which kube keeps for good in every process.
        WithoutExpiry,
        /// A client certificate instead of a token.
        ClientCertificate,
    }

    /// Whether the owner's shim saved the helper's answer for the others.
    #[derive(Debug, PartialEq)]
    enum Saved {
        Yes,
        No,
    }

    /// The owner saves only a token it may hand down, and kube always gets the helper's answer.
    #[rstest]
    #[case::fresh_token(Answer::Fresh, Saved::Yes)]
    // Handed down, it would make every child run the shim on every request.
    #[case::token_that_expires_too_soon(Answer::ExpiresTooSoon, Saved::No)]
    #[case::token_without_expiry(Answer::WithoutExpiry, Saved::Yes)]
    #[case::client_certificate(Answer::ClientCertificate, Saved::No)]
    #[tokio::test]
    async fn the_owner_saves_only_a_token_it_can_hand_down(
        #[case] answer: Answer,
        #[case] expected: Saved,
    ) {
        let directory = tempfile::tempdir().expect("a temp dir");
        let runs = directory.path().join("runs");
        let run_folder = directory.path().join("run");
        fs::create_dir(&run_folder).expect("the run's folder");
        let file = run_folder.join(FILE_NAME);
        let (credential, now) = match answer {
            Answer::Fresh => ("helper_credential.json", expires_at() - TimeDelta::hours(1)),
            Answer::ExpiresTooSoon => (
                "helper_credential.json",
                expires_at() - TimeDelta::minutes(4),
            ),
            Answer::WithoutExpiry => ("helper_without_expiry.json", Utc::now()),
            Answer::ClientCertificate => (
                "helper_certificate.json",
                expires_at() - TimeDelta::hours(1),
            ),
        };
        let args = shim_args(&file, ShimMode::Own, counting_helper(&runs, credential));

        let mut stdout = Vec::new();
        run_shim(&args, now, &mut stdout)
            .await
            .expect("the shim runs");

        assert_eq!(
            stdout,
            fs::read(testdata(credential)).expect("the testdata reads"),
            "kube must get the real helper's answer, unchanged"
        );
        let saved = match CredentialFile::read(&file) {
            Ok(document) if document.credentials.contains_key(TEST_CONFIG) => Saved::Yes,
            _ => Saved::No,
        };
        assert_eq!(saved, expected);
    }

    /// The saved token never holds anything of the helper's answer but the token, its expiry and
    /// its API version.
    #[tokio::test]
    async fn the_owner_saves_the_token_and_its_expiry_only() {
        let directory = tempfile::tempdir().expect("a temp dir");
        let file = directory.path().join(FILE_NAME);
        let args = shim_args(
            &file,
            ShimMode::Own,
            counting_helper(&directory.path().join("runs"), "helper_credential.json"),
        );

        run_shim(&args, expires_at() - TimeDelta::hours(1), &mut Vec::new())
            .await
            .expect("the shim runs");

        let saved: Value = serde_json::from_slice(&fs::read(&file).expect("the file was written"))
            .expect("the file is JSON");
        let expected: Value = serde_json::from_str(include_str!(
            "testdata/kube_credentials/saved_credential.json"
        ))
        .expect("valid testdata");
        assert_eq!(
            saved.pointer(&format!("/credentials/{TEST_CONFIG}")),
            Some(&expected),
            "nothing else of the helper's answer, such as a refresh token, may be saved"
        );
    }

    /// Like `~/.mirrord/auth.json`, the credential file and its lock are `0600`, in a `0700`
    /// folder.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_credential_file_is_readable_by_its_user_only() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().expect("a temp dir");
        let run_folder = directory.path().join("run");
        fs::create_dir(&run_folder).expect("the run's folder");
        fs::set_permissions(&run_folder, fs::Permissions::from_mode(0o755))
            .expect("open the folder up");
        let file = run_folder.join(FILE_NAME);
        let args = shim_args(
            &file,
            ShimMode::Own,
            counting_helper(&directory.path().join("runs"), "helper_credential.json"),
        );

        run_shim(&args, expires_at() - TimeDelta::hours(1), &mut Vec::new())
            .await
            .expect("the shim runs");

        let mode = |path: &Path| {
            fs::metadata(path)
                .expect("the path exists")
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode(&run_folder), 0o700);
        assert_eq!(mode(&file), 0o600);
        assert_eq!(mode(&file.with_extension("lock")), 0o600);
    }

    /// A child reading the file while its owner refreshes it gets the old token or the new one,
    /// never a mix of the two, nor a file it can't parse.
    #[test]
    fn a_read_during_a_refresh_sees_the_old_or_the_new_token() {
        let directory = tempfile::tempdir().expect("a temp dir");
        let file = directory.path().join(FILE_NAME);
        // Long enough that a write takes more than one block.
        let old = "old-".repeat(4096);
        let new = "new-".repeat(4096);
        let credential = |token: &str| SharedCredential {
            api_version: None,
            token: token.to_owned(),
            expires_at: None,
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime for the writer");
        runtime
            .block_on(save(&file, TEST_CONFIG.to_owned(), credential(&old)))
            .expect("the first save");

        let writer = {
            let file = file.clone();
            let (old, new) = (credential(&old), credential(&new));
            thread::spawn(move || {
                runtime.block_on(async {
                    for round in 0..60 {
                        let next = if round % 2 == 0 { &new } else { &old };
                        save(&file, TEST_CONFIG.to_owned(), next.clone())
                            .await
                            .expect("a refresh");
                    }
                })
            })
        };

        let mut reads = 0;
        while !writer.is_finished() {
            let read = handed_down(&file, TEST_CONFIG, Utc::now());
            match read {
                Ok(credential) => assert!(
                    credential.token == old || credential.token == new,
                    "a read must see one whole token, not a mix"
                ),
                Err(reason) => panic!("a read during a refresh failed: {reason:?}"),
            }
            reads += 1;
        }
        writer.join().expect("the writer finished");
        assert!(reads > 0, "the test must have read during the refreshes");
    }

    /// Whether the process that owned a run's folder still runs.
    enum Owner {
        Alive,
        Gone,
    }

    /// Whether the run's token is still valid.
    enum Token {
        Valid,
        Expired,
    }

    /// What startup did with the folder.
    #[derive(Debug, PartialEq)]
    enum Folder {
        Removed,
        Kept,
    }

    /// The pid of a process that ran and exited.
    fn gone_pid() -> u32 {
        let mut child = if cfg!(windows) {
            resolve_command("cmd").args(["/c", "exit"]).spawn()
        } else {
            resolve_command("true").spawn()
        }
        .expect("a short process starts");
        let pid = child.id();
        child.wait().expect("the short process exits");
        pid
    }

    /// Startup removes a crashed run's folder only once its owner is gone and its token expired,
    /// so a live run's children never lose their file.
    #[rstest]
    #[case::crashed_and_expired(Owner::Gone, Token::Expired, Folder::Removed)]
    #[case::crashed_but_still_valid(Owner::Gone, Token::Valid, Folder::Kept)]
    #[case::running(Owner::Alive, Token::Expired, Folder::Kept)]
    fn only_a_crashed_runs_expired_folder_is_removed(
        #[case] owner: Owner,
        #[case] token: Token,
        #[case] expected: Folder,
    ) {
        let runs = tempfile::tempdir().expect("a temp dir");
        let now = Utc::now();
        let owner_pid = match owner {
            Owner::Alive => std::process::id(),
            Owner::Gone => gone_pid(),
        };
        let expires_at = match token {
            Token::Valid => now + TimeDelta::hours(1),
            Token::Expired => now - TimeDelta::minutes(1),
        };
        let folder = runs.path().join(format!("{owner_pid}-leftover"));
        fs::create_dir(&folder).expect("the run's folder");
        let document = CredentialFile {
            owner_pid,
            credentials: BTreeMap::from([(
                TEST_CONFIG.to_owned(),
                SharedCredential {
                    api_version: None,
                    token: "leftover-token".to_owned(),
                    expires_at: Some(expires_at),
                },
            )]),
        };
        fs::write(
            folder.join(FILE_NAME),
            serde_json::to_vec(&document).expect("the document serializes"),
        )
        .expect("the file is written");

        remove_leftovers(runs.path(), now);

        let got = if folder.exists() {
            Folder::Kept
        } else {
            Folder::Removed
        };
        assert_eq!(got, expected);
    }

    /// The owner refreshes a token [`REFRESH_AHEAD`] before it expires, but never twice within
    /// [`MIN_REFRESH_GAP`], even for a token that never lasts that long.
    #[rstest]
    // Never refreshed: 10 minutes ahead.
    #[case::first_refresh(TimeDelta::hours(1), None, TimeDelta::minutes(50))]
    // Refreshed long ago: still 10 minutes ahead.
    #[case::long_after_the_last(
        TimeDelta::hours(1),
        Some(TimeDelta::zero()),
        TimeDelta::minutes(50)
    )]
    // The new token lasts 8 minutes: due at once, but held off for a minute.
    #[case::a_short_token_right_after_a_refresh(
        TimeDelta::minutes(8),
        Some(TimeDelta::zero()),
        TimeDelta::minutes(1)
    )]
    fn a_refresh_is_due_ahead_of_expiry_but_not_in_a_loop(
        #[case] lasts: TimeDelta,
        #[case] last_refresh: Option<TimeDelta>,
        #[case] due_in: TimeDelta,
    ) {
        let now = Utc::now();
        let due = refresh_due(now + lasts, last_refresh.map(|since| now - since));
        assert_eq!(due, now + due_in);
    }
}
