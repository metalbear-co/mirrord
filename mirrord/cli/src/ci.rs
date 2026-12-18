#![cfg_attr(windows, allow(unused))]
use std::{
    collections::{HashMap, HashSet},
    convert::Infallible,
    env::{self, temp_dir},
    io,
    ops::Not,
    path::{Path, PathBuf},
    time::Duration,
};
#[cfg(not(target_os = "windows"))]
use std::{fs::File, os::unix::process::ExitStatusExt, process::Stdio, time::SystemTime};

use ci_info::types::CiInfo;
use drain::Watch;
use mirrord_analytics::NullReporter;
use mirrord_auth::credentials::CiApiKey;
#[cfg(not(target_os = "windows"))]
use mirrord_command::resolve_tokio_command;
use mirrord_config::{
    LayerConfig, ci::CiConfig, config::ConfigContext, container::ContainerRuntime,
};
use mirrord_operator::{client::OperatorApi, crd::session::SessionCiInfo};
use mirrord_progress::{Progress, ProgressTracker};
#[cfg(not(target_os = "windows"))]
use nix::libc::{SIGINT, SIGKILL, SIGTERM};
#[cfg(not(target_os = "windows"))]
use rand::distr::{Alphanumeric, SampleString};
use serde::{Deserialize, Serialize};
#[cfg(not(target_os = "windows"))]
use tokio::{
    fs::create_dir_all,
    process::{Child, Command},
};
use tracing::Level;
use uuid::Uuid;

use crate::{
    CliError, CliResult, ci::error::CiError, config::ci::*, data::UserData,
    internal_proxy::IntProxyShutdown, session_store::LiveSessionStore,
};

pub(crate) mod container;
pub(crate) mod error;
pub(super) mod start;
pub(crate) mod stop;

/// Optional CI credentials for operator-backed `mirrord ci start` and `mirrord ci container`.
///
/// Supporting Free or Teams operators accept automatic ordinary credentials when this is unset.
/// CI retains the license tier's features. For Free and Teams CI, the operator limits each
/// target-routing loader to one ready pod per participating cluster, including with a supplied
/// key. Terminating pods may drain while replacements attach.
/// Enterprise and legacy installations require a key from [`generate_ci_api_key`]. The operator
/// enforces its license policy, and a supplied invalid key never falls back to ordinary
/// credentials. Without the operator, no API key is required. Local `mirrord ci stop` uses saved
/// process state and requires no operator credentials.
pub(crate) const MIRRORD_CI_API_KEY: &str = "MIRRORD_CI_API_KEY";

/// Alias for mirrord-for-ci results.
type CiResult<T> = Result<T, crate::ci::error::CiError>;

/// Try to load and decode the [`MIRRORD_CI_API_KEY`] env var.
pub(crate) fn ci_api_key_available() -> CiResult<Option<CiApiKey>> {
    match std::env::var(MIRRORD_CI_API_KEY) {
        Ok(api_key) => Ok(Some(CiApiKey::decode(&api_key)?)),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(fail @ env::VarError::NotUnicode(..)) => Err(CiError::EnvVar(MIRRORD_CI_API_KEY, fail)),
    }
}

/// Handle commands related to CI `mirrord ci ...`
#[mirrord_macros::boxed_future]
pub(crate) async fn ci_command(
    args: CiArgs,
    watch: Watch,
    user_data: &mut UserData,
) -> CliResult<()> {
    match args.command {
        CiCommand::ApiKey { config_file } => generate_ci_api_key(config_file).await,
        CiCommand::Start(exec_args) => Ok(start::CiStartCommandHandler::new(
            exec_args, watch, user_data,
        )
        .await?
        .handle()
        .await?),
        CiCommand::Stop => Ok(stop::CiStopCommandHandler::new(
            MirrordCiStore::sessions_dir(),
            ProgressTracker::from_env("mirrord ci stop"),
        )
        .handle()
        .await?),
        CiCommand::Container(container_args) => {
            Ok(
                container::CiContainerCommandHandler::new(container_args, watch, user_data)
                    .await?
                    .handle()
                    .await?,
            )
        }
    }
}

/// Generate a new API key for CI usage by calling the operator API:
/// `POST /mirrordclusteroperatorusercredentials`
#[tracing::instrument(level = Level::TRACE, ret)]
async fn generate_ci_api_key(config_file: Option<PathBuf>) -> CliResult<()> {
    let mut progress = ProgressTracker::from_env("mirrord ci api-key");

    let mut cfg_context =
        ConfigContext::default().override_env_opt(LayerConfig::FILE_PATH_ENV, config_file);
    let layer_config = crate::util::resolve_layer_config(&mut cfg_context)
        .await
        .inspect_err(|error| {
            progress.failure(Some(&format!("failed to read config from env: {error}")));
        })?;

    let operator_api = OperatorApi::try_new(&layer_config, &mut NullReporter::default(), &progress)
        .await?
        .ok_or_else(|| {
            progress.failure(Some("operator not found"));
            CliError::OperatorNotInstalled
        })?;

    operator_api.check_license_validity(&progress)?;

    let mut subtask = progress.subtask("creating API key");
    let api_key = operator_api
        .create_ci_api_key()
        .await
        .inspect_err(|error| {
            subtask.failure(Some(&format!("failed to create API key: {error}")));
        })?;
    subtask.success(Some(&format!(
        r#"mirrord CI API key:
{api_key}

Please store this securely! To use it in your CI/CD system, set it as the value of the
MIRRORD_CI_API_KEY environment variable.
"#
    )));

    progress.success(None);
    Ok(())
}

/// Sidecar container that is started as part of `mirrord ci container`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub(crate) struct MirrordCiManagedContainer {
    /// Container runtimes that we support (e.g. `docker`), see [`ContainerRuntime`].
    pub(crate) runtime: ContainerRuntime,

    /// Id of the container, so we can `{runtime} rm {container_id}` to kill it from `mirrord ci
    /// stop`.
    pub(crate) container_id: String,
}

/// Stores the [`MirrordCi`] information we need to execute commands like `mirrord ci start|stop`.
///
/// Each CI session has its own store, in its own directory under [`Self::SESSIONS_DIR_NAME`], so
/// the sessions that run on one machine never wait on each other, and `mirrord ci stop` can stop
/// them one at a time.
///
/// - Note that it does **not** store the [`CiApiKey`], this one lives only as an env var.
#[derive(Default, Clone, Debug, Serialize, Deserialize)]
// CI state survives across CLI invocations; missing fields must not prevent cleanup of known
// targets.
#[serde(default)]
struct MirrordCiStore {
    /// pid of the intproxy, stored when the intproxy starts.
    intproxy_pids: HashSet<u32>,

    /// pid of the extproxy, stored when `mirrord ci container` starts it.
    extproxy_pids: HashSet<u32>,

    /// pid of the sidecar runtime attach client, stored when `mirrord ci container` starts it.
    sidecar_pids: HashSet<u32>,

    /// Sidecar containers started by `mirrord ci container` that should be stopped via the
    /// container runtime.
    sidecar_containers: HashSet<MirrordCiManagedContainer>,

    /// Leader pid of each process group created for a background user command.
    ///
    /// Each background command uses `process_group(0)`, so its pid is also the process group id
    /// used to terminate its descendants.
    user_process_groups: HashSet<u32>,
}

impl LiveSessionStore for MirrordCiStore {
    type SessionsDirError = Infallible;

    const SESSIONS_DIR_NAME: &str = "mirrord-ci";

    /// Cannot fail for [`MirrordCiStore`], as [`temp_dir()`] is infallible.
    /// Call [`MirrordCiStore::sessions_dir()`] instead.
    fn try_sessions_dir() -> Result<PathBuf, Self::SessionsDirError> {
        Ok(temp_dir().join(Self::SESSIONS_DIR_NAME))
    }

    fn is_empty(&self) -> bool {
        self.intproxy_pids.is_empty()
            && self.extproxy_pids.is_empty()
            && self.sidecar_pids.is_empty()
            && self.sidecar_containers.is_empty()
            && self.user_process_groups.is_empty()
    }
}

impl MirrordCiStore {
    fn sessions_dir() -> PathBuf {
        Self::try_sessions_dir().expect("operation cannot fail for 'mirrord ci'")
    }
}

/// Spawns `command` as the leader of a new process group, so that `mirrord ci stop` can end it
/// together with its descendants by signalling the group, whose id is the child's pid.
#[cfg(not(target_os = "windows"))]
fn spawn_background_user_command(command: &mut Command) -> io::Result<Child> {
    command.process_group(0);
    command.spawn()
}

/// Retains explicit CI metadata independently of the optional [`CiApiKey`].
///
/// Operator-backed sessions use automatic ordinary credentials when the key is absent and the
/// operator advertises keyless CI for Free or Teams. CI retains the license tier's features; the
/// operator applies Free's target-loader pod allowance to Free and Teams CI in each participating
/// cluster. Existing keyless clients use the same capability on either tier. Missing keys are
/// rejected before credential issuance on operators without keyless CI. Supplied keys retain
/// their authentication errors, and the operator independently enforces its license policy.
///
/// `mirrord ci start` stores the process group of the background user command and the pid of our
/// intproxy so that we can stop these processes on `mirrord ci stop`.
#[derive(Debug)]
pub(super) struct MirrordCi {
    /// Overrides automatic ordinary credentials for operator-backed CI sessions.
    ci_api_key: Option<CiApiKey>,

    /// Directory of this CI session under [`MirrordCiStore::sessions_dir`], picked by
    /// [`MirrordCi::new`]. `mirrord ci start` passes it to its intproxy in `--mirrord-for-ci`, so
    /// that both processes use the same directory even if their environments differ.
    session_dir: PathBuf,

    /// Arguments for the mirrord for CI operations that involve starting something:
    /// - `mirrord ci start`
    /// - `mirrord ci container`
    ci_common_args: CiCommonArgs,
}

impl MirrordCi {
    #[cfg(not(target_os = "windows"))]
    async fn create_run_output_dir<P: Progress>(
        progress: &P,
        binary_path: &Path,
        CiConfig { output_dir, .. }: &CiConfig,
    ) -> CiResult<PathBuf> {
        let binary = binary_path
            .file_name()
            .unwrap_or(binary_path.as_os_str())
            .to_string_lossy();

        let parent_dir = output_dir
            .clone()
            .unwrap_or_else(|| temp_dir().join("mirrord"));

        let random_name: String = Alphanumeric.sample_string(&mut rand::rng(), 7);
        let timestamp = SystemTime::UNIX_EPOCH
            .elapsed()
            .expect("system time should not be earlier than UNIX EPOCH")
            .as_secs();
        let ci_run_output_dir = parent_dir.join(format!("{binary}-{timestamp}-{random_name}"));

        create_dir_all(&ci_run_output_dir).await?;

        progress.info(&format!(
            "mirrord ci files will be stored in {}",
            ci_run_output_dir.display()
        ));

        Ok(ci_run_output_dir)
    }

    /// Spawns the user command, and records a background one in [`MirrordCiStore`] so that
    /// `mirrord ci stop` can end it.
    ///
    /// A background command is spawned only once its session's lock is held, and recorded under
    /// that same lock: if the wait for the lock timed out after the spawn, the command would keep
    /// running with no record, out of reach of `mirrord ci stop`. A foreground command ends with
    /// this session, so it takes no lock and isn't recorded.
    #[cfg(not(target_os = "windows"))]
    async fn spawn_user_command<P: Progress>(
        &self,
        progress: &mut P,
        command: &mut Command,
        binary: &str,
        binary_args: &[String],
        lock_timeout: Duration,
    ) -> CiResult<Child> {
        let spawn_failed = |fail: io::Error| {
            progress.failure(Some(&fail.to_string()));
            CiError::BinaryExecuteFailed(binary.to_owned(), binary_args.to_vec())
        };

        // Both the program of `mirrord ci start` and the container runtime of
        // `mirrord ci container` would otherwise get the key from the CLI's environment.
        command.env_remove(MIRRORD_CI_API_KEY);

        if self.ci_common_args.foreground {
            return command.spawn().map_err(spawn_failed);
        }

        let mut session =
            MirrordCiStore::lock_or_create_session(&self.session_dir, lock_timeout).await?;
        // A background command inherits no descriptor for the lock file, because std opens files
        // with `O_CLOEXEC`, so the lock is released when this session drops it.
        let child = spawn_background_user_command(command).map_err(spawn_failed)?;
        if let Some(process_group) = child.id() {
            session.store.user_process_groups.insert(process_group);
            session.write().await?;
        }

        Ok(child)
    }

    /// Helper to access the [`CiApiKey`] when preparing the kube request headers.
    pub(super) fn api_key(&self) -> Option<&CiApiKey> {
        self.ci_api_key.as_ref()
    }

    /// Directory of this session, which `mirrord ci start` passes to its intproxy in
    /// `--mirrord-for-ci`, so that the intproxy records its pid in this session's state.
    pub(super) fn session_dir(&self) -> &Path {
        &self.session_dir
    }

    /// When intproxy starts, we need to retrieve its pid and store it in the state of its session
    /// (`session_dir`, from `--mirrord-for-ci`), so we can kill the intproxy later. Requiring the
    /// live shutdown owner prevents publishing the pid before its SIGTERM handler is registered.
    /// Waits up to [`MirrordCiStore::LOCK_TIMEOUT`] for the session's lock, and fails if another
    /// process holds it for longer.
    #[tracing::instrument(level = Level::TRACE, skip(_shutdown_handler), err)]
    pub(super) async fn prepare_intproxy(
        session_dir: &Path,
        _shutdown_handler: &IntProxyShutdown,
    ) -> CiResult<()> {
        MirrordCiStore::update(session_dir, MirrordCiStore::LOCK_TIMEOUT, |store| {
            store.intproxy_pids.insert(std::process::id());
        })
        .await
        .map_err(Into::into)
    }

    /// Prepares and runs the user binary with mirrord.
    ///
    /// Very similar to to how `mirrord exec` behaves, except that here we `spawn` a child process
    /// that'll keep running, and for background commands we store its process group in
    /// [`MirrordCiStore`] so we can terminate it and its descendants later.
    #[cfg(not(target_os = "windows"))]
    #[tracing::instrument(level = Level::TRACE, skip(progress), err)]
    pub(super) async fn prepare_command<P: Progress>(
        self,
        progress: &mut P,
        binary_path: &Path,
        binary_args: &[String],
        env_vars: &HashMap<String, String>,
        ci_config: &CiConfig,
    ) -> CiResult<()> {
        let binary = binary_path
            .file_name()
            // Safety: binary path is a resolved path, and  `file_name()` only fails
            // when the last part is `..`
            .expect("failed to get file name of binary path")
            .to_string_lossy();

        let ci_run_output_dir =
            Self::create_run_output_dir(progress, binary_path, ci_config).await?;

        let mut command = resolve_tokio_command(binary_path);
        command
            .args(binary_args.iter().skip(1))
            .envs(env_vars)
            .stdin(Stdio::null())
            .stdout(File::create(ci_run_output_dir.join("stdout"))?)
            .stderr(File::create(ci_run_output_dir.join("stderr"))?)
            .kill_on_drop(false);

        let mut child = self
            .spawn_user_command(
                progress,
                &mut command,
                &binary,
                binary_args,
                MirrordCiStore::LOCK_TIMEOUT,
            )
            .await?;

        let child_pid = child
            .id()
            .map(|pid| pid.to_string())
            .unwrap_or("unknown".to_owned());

        if self.ci_common_args.foreground {
            progress.info(&format!("waiting for child with pid {child_pid}"));
            match child.wait().await {
                Ok(status) => {
                    if status.success() {
                        progress.success(None);
                    } else if let Some(signal) = status.signal() {
                        match signal {
                            SIGKILL => progress.success(Some("process killed by SIGKILL")),
                            SIGTERM => progress.success(Some("process terminated by SIGTERM")),
                            SIGINT => progress.success(Some("process interrupted by SIGINT")),
                            _ => progress
                                .failure(Some(&format!("process exited with status: {}", status))),
                        };
                    }
                    Ok::<_, CiError>(())
                }
                Err(fail) => {
                    progress.failure(Some(&fail.to_string()));
                    Err(CiError::BinaryExecuteFailed(
                        binary.to_string(),
                        binary_args.to_vec(),
                    ))
                }
            }
        } else {
            progress.success(Some(&format!("child pid: {child_pid}")));
            Ok::<_, CiError>(())
        }
    }

    #[cfg(not(target_os = "windows"))]
    #[allow(clippy::too_many_arguments)]
    #[tracing::instrument(level = Level::TRACE, skip(progress), err)]
    pub(super) async fn prepare_container_command<P: Progress>(
        self,
        progress: &mut P,
        binary_path: &str,
        binary_args: &[String],
        extproxy_pid: Option<u32>,
        sidecar_pid: Option<u32>,
        sidecar_container: Option<MirrordCiManagedContainer>,
        ci_config: &CiConfig,
    ) -> CiResult<i32> {
        let binary_path = Path::new(binary_path);
        let binary = binary_path
            .file_name()
            .expect("failed to get file name of binary path")
            .to_string_lossy();

        // external proxy and sidecar already have started, so we want to record these and be able
        // to delete them with `mirrord ci stop` even if the following code fails.
        MirrordCiStore::update(&self.session_dir, MirrordCiStore::LOCK_TIMEOUT, |store| {
            store.extproxy_pids.extend(extproxy_pid);
            store.sidecar_pids.extend(sidecar_pid);
            store.sidecar_containers.extend(sidecar_container);
        })
        .await?;

        let mut command = resolve_tokio_command(binary_path);
        command.args(binary_args).kill_on_drop(false);

        // If `--foreground` don't write stdio to file.
        if self.ci_common_args.foreground {
            command
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit());
        } else {
            let ci_output_dir =
                Self::create_run_output_dir(progress, binary_path, ci_config).await?;

            command
                .stdin(Stdio::null())
                .stdout(File::create(ci_output_dir.join("stdout"))?)
                .stderr(File::create(ci_output_dir.join("stderr"))?);
        }

        let mut child = self
            .spawn_user_command(
                progress,
                &mut command,
                &binary,
                binary_args,
                MirrordCiStore::LOCK_TIMEOUT,
            )
            .await?;

        let child_pid = child
            .id()
            .map(|pid| pid.to_string())
            .unwrap_or("unknown".to_owned());

        if self.ci_common_args.foreground {
            progress.info(&format!("waiting for child with pid {child_pid}"));

            // If we don't stop progress here, it keeps looping forever when `--foreground` is used.
            progress.success(None);

            match child.wait().await {
                Ok(status) => {
                    if status.success() {
                        progress.success(None);
                        Ok::<_, CiError>(status.code().unwrap_or_default())
                    } else if let Some(signal) = status.signal() {
                        match signal {
                            SIGKILL => progress.success(Some("process killed by SIGKILL")),
                            SIGTERM => progress.success(Some("process terminated by SIGTERM")),
                            SIGINT => progress.success(Some("process interrupted by SIGINT")),
                            _ => progress
                                .failure(Some(&format!("process exited with status: {}", status))),
                        };
                        Ok::<_, CiError>(status.code().unwrap_or_default())
                    } else {
                        progress.failure(Some(&format!("process exited with status: {}", status)));
                        Ok::<_, CiError>(status.code().unwrap_or_default())
                    }
                }
                Err(fail) => {
                    progress.failure(Some(&fail.to_string()));
                    Err(CiError::BinaryExecuteFailed(
                        binary.to_string(),
                        binary_args.to_vec(),
                    ))
                }
            }
        } else {
            progress.success(Some(&format!("child pid: {child_pid}")));
            Ok::<_, CiError>(0)
        }
    }

    #[cfg(target_os = "windows")]
    pub(super) async fn prepare_command<P: Progress>(
        self,
        progress: &mut P,
        binary_path: &Path,
        binary_args: &[String],
        env_vars: &HashMap<String, String>,
        ci_config: &CiConfig,
    ) -> CiResult<()> {
        unimplemented!("Not supported on windows.");
    }

    /// Reads the env var [`MIRRORD_CI_API_KEY`], and picks the directory of a new CI session, to
    /// return a valid [`MirrordCi`].
    ///
    /// The directory is picked before any process of the session is spawned, so that each process
    /// records itself in the session's own state.
    #[tracing::instrument(level = Level::TRACE, ret, err)]
    pub(super) fn new(ci_common_args: CiCommonArgs) -> CiResult<Self> {
        let ci_api_key = ci_api_key_available()?;

        Ok(Self {
            ci_api_key,
            session_dir: MirrordCiStore::sessions_dir().join(Uuid::new_v4().to_string()),
            ci_common_args,
        })
    }

    /// Converts a [`CiInfo`] into a [`SessionCiInfo`] used by the operator.
    pub(super) fn info(&self) -> SessionCiInfo {
        let CiInfo { name, .. } = ci_info::get();

        let CiCommonArgs {
            foreground: _,
            environment,
            pipeline,
            triggered_by,
        } = self.ci_common_args.clone();

        SessionCiInfo {
            provider: name,
            environment,
            pipeline,
            triggered_by,
        }
    }

    pub(super) fn is_foreground(&self) -> bool {
        self.ci_common_args.foreground
    }

    /// Whether `mirrord ci start` runs the program as a child instead of replacing itself with it
    /// (`execve`): it runs in the background, or the program's output goes to files.
    pub(super) fn spawns_the_program(&self, config: &CiConfig) -> bool {
        self.is_foreground().not() || config.output_dir.is_some()
    }
}

#[cfg(all(test, not(target_os = "windows")))]
mod tests {
    use std::{
        collections::HashSet,
        ops::Not,
        os::unix::{fs::symlink, process::ExitStatusExt},
        process::Stdio,
        time::Duration,
    };

    use mirrord_command::resolve_tokio_command;
    use mirrord_progress::ProgressTracker;
    use nix::{
        sys::signal::{Signal, killpg},
        unistd::{Pid, getpgid},
    };
    use tokio::{
        io::{AsyncBufReadExt, BufReader},
        time::timeout,
    };

    use crate::session_store::{LiveSessionStore, SessionStoreError};

    use super::{CiCommonArgs, CiError, MirrordCi, MirrordCiStore, spawn_background_user_command};

    const LOCK_TIMEOUT: Duration = Duration::from_secs(1);

    #[test]
    fn ci_store_defaults_missing_fields() {
        let store: MirrordCiStore = serde_json::from_str(r#"{"intproxy_pids":[1234]}"#).unwrap();

        assert_eq!(store.intproxy_pids, HashSet::from([1234]));
        assert!(store.user_process_groups.is_empty());
    }

    #[tokio::test]
    async fn ci_store_rejects_invalid_files_and_replaces_complete_state() {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_dir = temp_dir.path();
        let path = MirrordCiStore::state_path(session_dir);

        assert!(
            MirrordCiStore::read_from_file_or_default(&path)
                .await
                .unwrap()
                .is_empty()
        );

        for contents in ["", "{\"intproxy_pids\":"] {
            tokio::fs::write(&path, contents).await.unwrap();
            assert!(
                MirrordCiStore::read_from_file_or_default(&path)
                    .await
                    .is_err()
            );
            assert_eq!(tokio::fs::read_to_string(&path).await.unwrap(), contents);
            assert!(
                MirrordCiStore::update(session_dir, LOCK_TIMEOUT, |_| {})
                    .await
                    .is_err()
            );
            assert_eq!(tokio::fs::read_to_string(&path).await.unwrap(), contents);
        }

        // `MirrordCiStore::update` reads before it writes, so it rejects the damaged file; start
        // from a missing one.
        tokio::fs::remove_file(&path).await.unwrap();
        MirrordCiStore::update(session_dir, LOCK_TIMEOUT, |store| {
            store.intproxy_pids.insert(1234);
        })
        .await
        .unwrap();
        assert_eq!(
            MirrordCiStore::read_from_file_or_default(&path)
                .await
                .unwrap()
                .intproxy_pids,
            HashSet::from([1234])
        );

        MirrordCiStore::update(session_dir, LOCK_TIMEOUT, |store| {
            store.intproxy_pids.clear()
        })
        .await
        .unwrap();
        assert!(
            MirrordCiStore::read_from_file_or_default(&path)
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// A writer that was killed before it replaced the state file leaves the temporary state file
    /// behind. The next write of the session must still succeed, or the session's later records,
    /// such as a background command that is already running, would never reach the state.
    #[tokio::test]
    async fn update_succeeds_after_killed_writer_left_temporary_state_file() {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_dir = temp_dir.path().join("session");
        std::fs::create_dir_all(&session_dir).unwrap();
        std::fs::write(
            session_dir.join(MirrordCiStore::TEMPORARY_STATE_FILE_NAME),
            "{",
        )
        .unwrap();

        MirrordCiStore::update(&session_dir, LOCK_TIMEOUT, |store| {
            store.intproxy_pids.insert(42);
        })
        .await
        .unwrap();

        let store =
            MirrordCiStore::read_from_file_or_default(&MirrordCiStore::state_path(&session_dir))
                .await
                .unwrap();
        assert_eq!(store.intproxy_pids, HashSet::from([42]));
    }

    /// A session whose directory exists but whose lock file can't be created, here because
    /// `session.lock` is a dangling symlink, must fail with the open's error rather than be taken
    /// for a removed session, which `MirrordCiStore::update` would create again forever.
    #[tokio::test]
    async fn update_with_dangling_lock_symlink_fails() {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_dir = temp_dir.path().join("session");
        std::fs::create_dir_all(&session_dir).unwrap();
        let lock_path = MirrordCiStore::lock_path(&session_dir);
        symlink(temp_dir.path().join("missing").join("lock"), &lock_path).unwrap();

        let result = timeout(
            Duration::from_secs(3),
            MirrordCiStore::update(&session_dir, LOCK_TIMEOUT, |_| {}),
        )
        .await
        .expect("update did not return within 3 s (LOCK_TIMEOUT is 1 s)");
        assert!(
            matches!(
                &result,
                Err(SessionStoreError::SessionFile { operation: "open", path, .. }) if *path == lock_path
            ),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn ci_store_contested_write_preserves_existing_state() {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_dir = temp_dir.path();
        MirrordCiStore::update(session_dir, LOCK_TIMEOUT, |store| {
            store.intproxy_pids.insert(1234);
        })
        .await
        .unwrap();

        let lock = MirrordCiStore::lock_or_create_session(session_dir, Duration::ZERO)
            .await
            .unwrap();
        assert!(matches!(
            MirrordCiStore::update(session_dir, Duration::from_millis(100), |store| {
                *store = MirrordCiStore::default()
            })
            .await,
            Err(SessionStoreError::SessionLocked { .. })
        ));
        assert_eq!(
            MirrordCiStore::read_from_file_or_default(&MirrordCiStore::state_path(session_dir))
                .await
                .unwrap()
                .intproxy_pids,
            HashSet::from([1234])
        );
        drop(lock);
    }

    /// The processes of one session (the CLI and its intproxy) contend for its lock; the later one
    /// must wait for it and keep the targets the earlier one recorded.
    #[tokio::test]
    async fn ci_store_update_waits_for_lock_and_keeps_existing_state() {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_dir = temp_dir.path().to_owned();

        let mut session = MirrordCiStore::lock_or_create_session(&session_dir, Duration::ZERO)
            .await
            .unwrap();
        let holder = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            session.store.intproxy_pids.insert(1234);
            session.write().await.unwrap();
            drop(session);
        });

        MirrordCiStore::update(&session_dir, LOCK_TIMEOUT, |store| {
            store.intproxy_pids.insert(5678);
        })
        .await
        .unwrap();
        holder.await.unwrap();

        assert_eq!(
            MirrordCiStore::read_from_file_or_default(&MirrordCiStore::state_path(&session_dir))
                .await
                .unwrap()
                .intproxy_pids,
            HashSet::from([1234, 5678])
        );
    }

    /// Waits until exactly `count` descriptors of this process are open on the file at
    /// `lock_path`. A descriptor of a deleted file doesn't count, because `/proc` reads its target
    /// as `<path> (deleted)`.
    #[cfg(target_os = "linux")]
    async fn wait_for_open_lock_files(lock_path: &std::path::Path, count: usize) {
        timeout(Duration::from_secs(5), async {
            loop {
                let mut open = 0;
                let mut descriptors = tokio::fs::read_dir("/proc/self/fd").await.unwrap();
                while let Some(descriptor) = descriptors.next_entry().await.unwrap() {
                    // Descriptors close while the directory is read, so a failed read is skipped.
                    if tokio::fs::read_link(descriptor.path())
                        .await
                        .is_ok_and(|target| target == lock_path)
                    {
                        open += 1;
                    }
                }
                if open == count {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("expected {count} open descriptors of {lock_path:?}"));
    }

    /// `mirrord ci stop` deletes the lock file of a session it removes while it holds the lock,
    /// and a process of the session can have opened that file before the deletion. Once the stop
    /// releases the lock, that process must wait for the lock file now at the lock path, here a
    /// replacement that a later process of the session holds, instead of taking the lock of the
    /// deleted file and writing the state while the replacement's holder writes it too.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn ci_store_update_waits_for_lock_file_replaced_after_removal() {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_dir = tokio::fs::canonicalize(temp_dir.path())
            .await
            .unwrap()
            .join("session");
        let lock_path = MirrordCiStore::lock_path(&session_dir);

        let stop_lock = MirrordCiStore::lock_or_create_session(&session_dir, Duration::ZERO)
            .await
            .unwrap();
        let waiter_dir = session_dir.clone();
        let waiter = tokio::spawn(async move {
            MirrordCiStore::update(&waiter_dir, LOCK_TIMEOUT, |store| {
                store.intproxy_pids.insert(1234);
            })
            .await
        });
        // The stop's descriptor and the one the waiter opened before the removal.
        wait_for_open_lock_files(&lock_path, 2).await;

        stop_lock.remove_session().await.unwrap();
        let mut replacement = MirrordCiStore::lock_or_create_session(&session_dir, Duration::ZERO)
            .await
            .unwrap();
        drop(stop_lock);
        // The replacement's descriptor and the one the waiter opened at the lock path again.
        wait_for_open_lock_files(&lock_path, 2).await;
        assert!(waiter.is_finished().not());

        replacement.store.intproxy_pids.insert(5678);
        replacement.write().await.unwrap();
        drop(replacement);
        waiter.await.unwrap().unwrap();

        assert_eq!(
            MirrordCiStore::read_from_file_or_default(&MirrordCiStore::state_path(&session_dir))
                .await
                .unwrap()
                .intproxy_pids,
            HashSet::from([1234, 5678])
        );
    }

    /// A background user command runs only once the CLI holds its session's lock, so a lock
    /// timeout can't leave it running with no record for `mirrord ci stop`. A foreground command
    /// ends with its session, so it neither waits for the lock nor is recorded.
    #[tokio::test]
    async fn ci_user_command_background_spawns_only_under_lock() {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_dir = temp_dir.path();
        let state_path = MirrordCiStore::state_path(session_dir);
        let sentinel = temp_dir.path().join("sentinel");
        let script = format!("touch '{}'", sentinel.display());
        let user_command = || {
            let mut command = resolve_tokio_command("sh");
            command.args(["-c", &script]).kill_on_drop(true);
            command
        };
        let mut progress = ProgressTracker::null();
        let background = MirrordCi {
            ci_api_key: None,
            session_dir: session_dir.to_owned(),
            ci_common_args: CiCommonArgs::default(),
        };
        let foreground = MirrordCi {
            ci_api_key: None,
            session_dir: session_dir.to_owned(),
            ci_common_args: CiCommonArgs {
                foreground: true,
                ..Default::default()
            },
        };

        let lock = MirrordCiStore::lock_or_create_session(session_dir, Duration::ZERO)
            .await
            .unwrap();
        let timed_out = background
            .spawn_user_command(
                &mut progress,
                &mut user_command(),
                "sh",
                &[],
                Duration::from_millis(100),
            )
            .await;
        assert!(matches!(timed_out, Err(CiError::SessionLocked { .. })));
        // A command spawned before the timeout would have had this long to create the sentinel.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(sentinel.exists().not());

        let mut foreground_child = foreground
            .spawn_user_command(
                &mut progress,
                &mut user_command(),
                "sh",
                &[],
                Duration::from_millis(100),
            )
            .await
            .unwrap();
        timeout(Duration::from_secs(5), foreground_child.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(
            MirrordCiStore::read_from_file_or_default(&state_path)
                .await
                .unwrap()
                .is_empty()
        );
        drop(lock);

        let mut background_child = background
            .spawn_user_command(&mut progress, &mut user_command(), "sh", &[], LOCK_TIMEOUT)
            .await
            .unwrap();
        let background_pid = background_child.id().expect("spawned child has a pid");
        assert_eq!(
            MirrordCiStore::read_from_file_or_default(&state_path)
                .await
                .unwrap()
                .user_process_groups,
            HashSet::from([background_pid])
        );
        timeout(Duration::from_secs(5), background_child.wait())
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn ci_process_group_background_spawn_leads_group_containing_descendant() {
        let mut command = resolve_tokio_command("sh");
        command
            .args(["-c", "sh -c 'sleep 30 & echo $!; wait' & wait"])
            .stdout(Stdio::piped())
            .kill_on_drop(true);

        let mut child = spawn_background_user_command(&mut command).unwrap();
        let child_pid = child.id().expect("spawned child has a pid");
        let process_group = Pid::from_raw(child_pid as i32);
        let stdout = child.stdout.take().expect("stdout is piped");
        let mut descendant_pid = String::new();
        timeout(
            Duration::from_secs(5),
            BufReader::new(stdout).read_line(&mut descendant_pid),
        )
        .await
        .expect("descendant announces readiness")
        .unwrap();
        let descendant_pid = Pid::from_raw(descendant_pid.trim().parse().unwrap());

        assert_eq!(getpgid(Some(process_group)).unwrap(), process_group);
        assert_eq!(getpgid(Some(descendant_pid)).unwrap(), process_group);

        killpg(process_group, Signal::SIGKILL).unwrap();
        let status = timeout(Duration::from_secs(5), child.wait())
            .await
            .expect("child exits after SIGKILL")
            .unwrap();
        assert_eq!(status.signal(), Some(Signal::SIGKILL as i32));
    }
}
