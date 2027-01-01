#[cfg(target_os = "macos")]
use std::ffi::OsString;
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    net::SocketAddr,
    num::NonZeroU16,
    ops::Not,
    time::Duration,
};
#[cfg(windows)]
use std::{ffi::OsStr, path::PathBuf, sync::OnceLock};

use itertools::Itertools;
use mirrord_analytics::{
    AnalyticsError, AnalyticsReporter, MIRRORD_KUBE_VERSION_MAJOR_ENV,
    MIRRORD_KUBE_VERSION_MINOR_ENV, Reporter,
};
use mirrord_command::resolve_tokio_command;
#[cfg(any(windows, test))]
use mirrord_config::MIRRORD_LAYER_CRASH_REPORTING;
use mirrord_config::{
    LayerConfig, MIRRORD_LAYER_INTPROXY_ADDR, MIRRORD_LAYER_TARGET_CONTAINER_PORTS,
    MIRRORD_TEST_INTPROXY_ADDR, config::ConfigError,
    external_proxy::MIRRORD_EXTPROXY_TLS_SETUP_PEM, feature::env::mapper::EnvVarsRemapper,
    util::GIT_BRANCH,
};
#[cfg(windows)]
use mirrord_config::{MIRRORD_CRASH_EPHEMERAL_DIR, MIRRORD_LAYER_CRASH_MONITOR_ADDR};
use mirrord_debug_hold::env::dotnet_ports;
use mirrord_intproxy::agent_conn::AgentConnectInfo;
#[cfg(windows)]
use mirrord_layer_lib::process::windows::execution::MIRRORD_LAYER_FILE_ENV;
use mirrord_operator::{
    client::{
        OperatorSession, SessionShareReadError, SessionShareReader, SessionStartupErrorReader,
    },
    crd::NewOperatorFeature,
};
use mirrord_progress::{
    IdeAction, IdeMessage, LineMode, NotificationLevel, Progress, ProgressTracker,
    messages::{LOCAL_SHARE_NOTE, LOCAL_SHARE_VIA_OPERATOR_NOTE},
};
use mirrord_protocol::{EnvVars, GetEnvVarsRequest};
use mirrord_protocol_api::client::{MirrordClient, MirrordClientRetry};
use mirrord_remote_layer_protocol::{APP_ARGV_ENV, APP_ARGV_ERROR_ENV};
#[cfg(target_os = "macos")]
use mirrord_sip::{
    MIRRORD_BINARIES_DIR_PATH_BUF, MIRRORD_SIP_X64_FALLBACK_ENV, SipError, SipPatchOptions,
    extract_sip_binaries,
    rosetta::{MIRRORD_ROSETTA_FALLBACKS_PATH_ENV, rosetta_fallbacks_path},
    sip_patch,
};
use mirrord_tls_util::SecureChannelSetup;
use mirrord_up::APPEND_REMOTE_ARGV_ENV;
use serde::Serialize;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, ChildStderr},
    select,
    sync::mpsc::{self, UnboundedReceiver},
    time::MissedTickBehavior,
};
use tokio_util::sync::CancellationToken;
use tracing::{Level, debug, trace};

#[cfg(target_os = "macos")]
use crate::extract::extract_arm64;
#[cfg(unix)]
use crate::util::reparent_to_init;
use crate::{
    CliResult, MirrordCi,
    ci::MIRRORD_CI_API_KEY,
    connection::{AGENT_CONNECT_INFO_ENV_KEY, ConnectData, create_and_connect},
    connector::AgentConnector,
    error::{CliError, LocalShareError},
    extract::extract_library,
    lambda,
    up::MirrordUp,
    util::remove_proxy_env,
};

/// Returns the gzipped tar of the macOS utilities that the CLI uses to run SIP-protected programs.
#[cfg(target_os = "macos")]
fn compressed_sip_binaries() -> std::borrow::Cow<'static, [u8]> {
    #[cfg(feature = "standalone")]
    let archive = include_bytes!(env!("MIRRORD_BUNDLED_SIP_BINARIES"))
        .as_slice()
        .into();

    #[cfg(not(feature = "standalone"))]
    let archive = {
        let path = mirrord_runfiles::rlocation!(env!("MIRRORD_BUNDLED_SIP_BINARIES"));
        std::fs::read(&path)
            .unwrap_or_else(|error| panic!("can't read {}: {error}", path.display()))
            .into()
    };

    archive
}

/// Environment variable for saving the execution kind for analytics.
pub const MIRRORD_EXECUTION_KIND_ENV: &str = "MIRRORD_EXECUTION_KIND";

/// Alias to "LD_PRELOAD" enviromnent variable used to mount mirrord-layer on linux targets and as
/// part of the `mirrord container` command.
pub(crate) const LINUX_INJECTION_ENV_VAR: &str = "LD_PRELOAD";

#[cfg(target_os = "linux")]
pub(crate) const INJECTION_ENV_VAR: &str = LINUX_INJECTION_ENV_VAR;

#[cfg(target_os = "macos")]
pub(crate) const INJECTION_ENV_VAR: &str = "DYLD_INSERT_LIBRARIES";

#[derive(Clone, Copy, Debug)]
pub(crate) enum CrashReporting {
    Enabled,
    Disabled,
}

impl CrashReporting {
    #[cfg(any(windows, test))]
    fn configure_environment(self, env_vars: &mut HashMap<String, String>) -> bool {
        let enabled = matches!(self, Self::Enabled);
        env_vars.insert(
            MIRRORD_LAYER_CRASH_REPORTING.to_owned(),
            enabled.to_string(),
        );
        enabled
    }
}

/// A handle to a running mirrord proxy (either internal proxy or external proxy).
#[derive(Debug, Serialize)]
pub(crate) struct MirrordExecution {
    /// Variables to set in the user application environment.
    pub environment: HashMap<String, String>,

    /// Proxy process.
    /// Empty if the internal proxy was not spawned by this process (e.g. when
    /// MIRRORD_TEST_INTPROXY_ADDR is set).
    #[serde(skip)]
    child: Option<Child>,

    /// The per-session Windows crash-dump monitor process.
    ///
    /// Not killed on drop: the monitor self-exits when it sees this CLI die, so a crash dialog can
    /// outlive the session until the user dismisses it. The field is never read directly.
    #[cfg(windows)]
    #[serde(skip)]
    #[allow(dead_code)]
    crash_monitor: Option<Child>,

    /// The path to the patched binary, if patched for SIP sidestepping.
    pub patched_path: Option<String>,

    /// Variables to unset in the user application environment.
    pub env_to_unset: Vec<String>,

    /// Whether this run uses mirrord operator.
    pub uses_operator: bool,

    /// Set when the target is an AWS Lambda function, whose invocations come on this port. The
    /// user's process then runs under the local runtime adapter.
    #[serde(skip)]
    pub lambda_invocation_port: Option<NonZeroU16>,

    /// The link that the operator created for this run, when it started with `share`.
    ///
    /// [`report_share_link`] prints it before the application starts. On Windows, where the
    /// internal proxy stays the CLI's child, [`Self::wait`] reports an internal proxy that failed
    /// while it is set, because the link no longer reaches the application once the session's
    /// connections end.
    /// On Unix the internal proxy is reparented to init, so a failure there shows only in the
    /// internal proxy log.
    ///
    /// Not serialized: the IDEs get the link from [`report_share_link`], so the execution JSON
    /// that they parse has no field for it.
    #[serde(skip)]
    pub share_link: Option<LocalShareLink>,

    /// Arguments to append to the application's command: the target task's own, when `mirrord
    /// up` asked for them ([`APPEND_REMOTE_ARGV_ENV`]).
    ///
    /// Not serialized: only `mirrord exec` appends them.
    #[serde(skip)]
    pub remote_args: RemoteArgs,
}

/// The target task's arguments, which `mirrord exec` appends to the application's command.
///
/// They can carry secrets, so [`Debug`] shows only how many there are.
#[derive(Default)]
pub(crate) struct RemoteArgs(pub Vec<String>);

impl std::fmt::Debug for RemoteArgs {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "[{} arguments]", self.0.len())
    }
}

/// The share link that the operator recorded for this session when it connected. Requests to it
/// reach the application while the application listens on the port that the link opens. When
/// they don't, they get an error page if the link goes through the operator
/// ([`Self::via_operator`]), and the target's own service otherwise.
#[derive(Debug)]
pub(crate) struct LocalShareLink {
    /// The URL that share-ingress routes to the session.
    pub url: String,
    /// The port of the target that the link opens.
    pub entry_port: u16,
    /// Whether the link goes through the operator, so it never reaches the target. The operator
    /// picks the path, because it depends on the installed share-ingress, so its features alone
    /// don't tell.
    pub via_operator: bool,
}

/// How long [`read_share_link`] reads a link that the operator doesn't serve yet before it fails.
const SHARE_LINK_MISSING_GRACE: Duration = Duration::from_secs(2);

/// The wait between two reads of a link that the operator doesn't serve yet.
const SHARE_LINK_MISSING_RETRY: Duration = Duration::from_millis(100);

/// Reads the share link that the operator created when this shared session connected, so that the
/// CLI can print it before the application starts.
///
/// It is read here, before anything starts, so that roles that don't allow reading it, or an
/// operator that didn't create it, fail the session with an error the user sees in the terminal.
///
/// The operator serves the session from its watch of the session objects, which can lag behind
/// the connect that created the session, so a missing link is read again for a short while
/// before it counts as missing.
#[mirrord_macros::boxed_future]
async fn read_share_link(
    config: &LayerConfig,
    session: &OperatorSession,
) -> CliResult<LocalShareLink> {
    let reader = SessionShareReader::new(config, session).await?;
    let missing_until = tokio::time::Instant::now() + SHARE_LINK_MISSING_GRACE;
    let share = loop {
        match reader.read().await {
            Ok(Some(share)) => break Some(share),
            Ok(None) if tokio::time::Instant::now() < missing_until => {
                tokio::time::sleep(SHARE_LINK_MISSING_RETRY).await;
            }
            Ok(None) => break None,
            Err(SessionShareReadError::Operator(error)) => return Err(error.into()),
            Err(error) => return Err(LocalShareError::ReadLink(error).into()),
        }
    };
    let Some(share) = share else {
        return Err(LocalShareError::Operator(
            "The operator didn't return this session's share link. Restart the session.".to_owned(),
        )
        .into());
    };
    Ok(LocalShareLink {
        url: share.url,
        entry_port: share.entry_port,
        via_operator: share.via_operator,
    })
}

/// How often [`connect_client`] reads the session's start-up error while the handshake waits for
/// an agent. The operator retries a failed agent every few seconds, so reading more often would
/// mostly read the same error again. A healthy handshake ends well before the first read.
const STARTUP_ERROR_READ_INTERVAL: Duration = Duration::from_secs(3);

/// Runs the protocol handshake with the agent, and, through an operator that serves it, tells
/// the user why the operator can't start or connect to the agent while the handshake waits.
///
/// The operator keeps retrying an agent that fails to start, such as an agent pod that an
/// admission policy denies, or that it fails to connect to, and the handshake only waits for an
/// agent, so without this the user sees nothing until the handshake times out, and then only the
/// timeout. So the CLI reads the session's latest start-up error every
/// [`STARTUP_ERROR_READ_INTERVAL`] while the handshake runs, and shows it once for each failing
/// agent target.
///
/// The CLI keeps the error until a read finds none. The operator usually serves none because it
/// cleared the error, such as after an agent loaded, and a read that finds none is the only
/// signal the CLI gets for that. A failed read says nothing either way, so the CLI keeps the
/// error it has. When the handshake fails, one more read decides whether the session still has
/// an error, and only a failed read falls back to the kept one. When the CLI has an error, it fails
/// with [`CliError::AgentStartupFailed`]. That error shows the operator's error first, because
/// the handshake's error, usually its timeout, is mostly a symptom of it, and then the
/// handshake's error, in case the handshake failed for a reason of its own.
///
/// The handshake isn't cut short on an error, because the operator keeps retrying, and a denial
/// can clear, such as a resource quota that frees up.
#[mirrord_macros::boxed_future]
async fn connect_client(
    config: &LayerConfig,
    connector: AgentConnector,
    progress: &ProgressTracker,
) -> CliResult<MirrordClient> {
    // A targetless session's view isn't served on the namespaced route that the reader uses
    // (`SessionStartupErrorReader::new`). The CLI resolves the session's target from
    // `config.target`, so `is_targetless` names exactly those sessions.
    let reader = if let AgentConnector::Operator(operator) = &connector
        && config.target.is_targetless().not()
        && operator
            .api
            .operator()
            .spec
            .supported_features()
            .contains(&NewOperatorFeature::SessionStartupError)
        && let Some(reader) = SessionStartupErrorReader::new(&operator.api, &operator.session)
    {
        reader
    } else {
        return Ok(connector.into_client().await?);
    };

    let mut client = std::pin::pin!(connector.into_client());
    let mut read_interval = tokio::time::interval_at(
        tokio::time::Instant::now() + STARTUP_ERROR_READ_INTERVAL,
        STARTUP_ERROR_READ_INTERVAL,
    );
    read_interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut shown_targets = BTreeSet::new();
    let mut latest_error = None;

    let result = loop {
        // The read runs in the arm's future rather than in its body, because the handshake only
        // makes progress while `client` is polled, and a body would stop polling it until the
        // read finished.
        let read = async {
            read_interval.tick().await;
            reader.read().await
        };

        select! {
            result = &mut client => break result,
            read = read => match read {
                Ok(Some(error)) => {
                    if shown_targets.insert(error.target.clone()) {
                        progress.warning(&format!(
                            "The operator couldn't start or connect to the agent for {}, and \
                            keeps trying: {}",
                            error.target, error.message
                        ));
                    }
                    latest_error = Some(error);
                }
                Ok(None) => latest_error = None,
                Err(..) => {}
            }
        }
    };

    let handshake_error = match result {
        Ok(client) => return Ok(client),
        Err(error) => error,
    };

    // The operator keeps serving the session for a while after its last connection closes, so a
    // last read can still find an error that came after the latest periodic one, or find none
    // after the operator cleared it.
    let Some(startup_error) = reader.read().await.unwrap_or(latest_error) else {
        return Err(handshake_error.into());
    };

    Err(CliError::AgentStartupFailed {
        startup_error,
        handshake_error: Box::new(handshake_error),
    })
}

/// Identifies the share link notification in the IDEs.
const SHARE_LINK_IDE_ID: &str = "share_link";

/// Tells the user the link that the operator created for this shared session, before the
/// application starts.
///
/// Nothing reports on the link after that: on Unix the CLI becomes the application, and the
/// internal proxy runs detached, so the text says up front where requests to the link go, how long
/// the link lasts, and where a failure is logged.
///
/// `line_mode` is the tracker's [`ProgressTracker::line_mode`]. A line mode prints the text as an
/// `info` line. A spinner keeps the text for after its task finishes, because a spinner drops its
/// `info` lines when stderr isn't a terminal.
pub(crate) fn report_share_link<P: Progress>(
    progress: &mut P,
    line_mode: Option<LineMode>,
    link: &LocalShareLink,
    config: &LayerConfig,
) -> CliResult<()> {
    let local_port = config
        .feature
        .network
        .incoming
        .port_mapping
        .get_by_right(&link.entry_port)
        .copied()
        .unwrap_or(link.entry_port);
    let (otherwise, note) = if link.via_operator {
        (
            ", and get an error page otherwise",
            LOCAL_SHARE_VIA_OPERATOR_NOTE,
        )
    } else {
        (
            ", and the service running in the cluster otherwise",
            LOCAL_SHARE_NOTE,
        )
    };
    let text = format!(
        "Share link: {url}\nRequests to it reach your application while it listens on port \
{local_port}{otherwise}. The link lasts as long as this session. If the session fails, mirrord \
stops your application and writes why to the internal proxy log at {log}.\n{note}",
        url = link.url,
        log = config.internal_proxy.log_destination.display(),
    );

    progress.ide(serde_json::to_value(IdeMessage {
        id: SHARE_LINK_IDE_ID.to_owned(),
        level: NotificationLevel::Info,
        text: text.clone(),
        actions: HashSet::from([IdeAction::Link {
            label: "Open share link".to_owned(),
            link: link.url.clone(),
        }]),
    })?);

    match line_mode {
        Some(_) => progress.info(&text),
        None => progress.add_to_print_buffer(&format!("\n{text}")),
    }

    Ok(())
}

/// The internal proxy's log, for the crash monitor to bundle.
#[cfg(windows)]
struct IntproxyLog {
    /// The file.
    path: PathBuf,
    /// Its length before the session: where the session's part of it starts.
    start: u64,
}

/// The internal proxy that the application's layer connects to: one that
/// [`MirrordExecution::spawn_agent_and_intproxy`] started, or one that is already running
/// ([`MirrordExecution::setup_existing_intproxy`]).
struct SpawnedIntproxy {
    /// Variables for the application: the target's environment and where the layer finds the
    /// internal proxy.
    env_vars: HashMap<String, String>,
    /// The internal proxy process, or `None` when the internal proxy was already running.
    child: Option<Child>,
    /// Whether the agent connection goes through the mirrord operator.
    uses_operator: bool,
    /// The share link of a run started with `share`.
    share_link: Option<LocalShareLink>,
    /// See [`MirrordExecution::remote_args`].
    remote_args: RemoteArgs,
    /// See [`MirrordExecution::lambda_invocation_port`].
    lambda_invocation_port: Option<NonZeroU16>,
}

/// Struct that when dropped will cancel the token and wait on the join handle
/// then update progress with the warnings returned.
struct DropProgress<'a, P>
where
    P: Progress,
{
    progress: &'a P,
    cancellation_token: CancellationToken,
    stderr_rx: UnboundedReceiver<String>,
}

impl<P> Drop for DropProgress<'_, P>
where
    P: Progress,
{
    fn drop(&mut self) {
        self.cancellation_token.cancel();

        while let Ok(line) = self.stderr_rx.try_recv() {
            self.progress
                .warning(format!("internal proxy stderr: {line}").as_str());
        }
    }
}

/// Creates a task that reads stderr and returns a vector of warnings at the end.
/// Caller should cancel the token and wait on join handle.
async fn watch_stderr<P>(stderr: ChildStderr, progress: &P) -> DropProgress<'_, P>
where
    P: Progress,
{
    let cancellation_token = CancellationToken::new();
    let stderr_reader_token = cancellation_token.clone();

    let (stderr_tx, stderr_rx) = mpsc::unbounded_channel();

    tokio::spawn(async move {
        let mut stderr = BufReader::new(stderr).lines();

        loop {
            select! {
                _ = stderr_reader_token.cancelled() => {
                    trace!("watch_stderr cancelled");
                    break;
                }

                line = stderr.next_line() => {
                    match line {
                        Ok(Some(line)) => {
                            debug!("watch_stderr got line {line:?}",);
                            if stderr_tx.send(line).is_err() {
                                break;
                            }
                        },
                        Ok(None) => {
                            trace!("watch_stderr finished");
                            break;
                        }
                        Err(error) => {
                            trace!("watch_stderr error: {error}");
                            break;
                        }
                    }
                }
            }
        }
    });

    DropProgress {
        cancellation_token,
        stderr_rx,
        progress,
    }
}

impl MirrordExecution {
    /// Gets the child id of [`MirrordExecution`].
    ///
    /// Used so we can store the `external proxy` pid when running `mirrord ci container`.
    pub(crate) fn child_id(&self) -> Option<u32> {
        self.child.as_ref().and_then(|child| child.id())
    }

    /// Makes the agent connection and starts the internal proxy child process.
    ///
    /// # Internal proxy
    ///
    /// The internal proxy will be killed as soon as this struct is dropped.
    /// It **does not** happen when you `exec` into user binary, because Rust destructors are not
    /// run. The whole process is instantly replaced by the OS.
    ///
    /// Therefore, everything should work fine when you create [`MirrordExecution`] with this
    /// function and then either:
    /// 1. Drop this struct when an error occurs,
    /// 2. Successfully `exec`,
    /// 3. Wait for intproxy exit with [`MirrordExecution::wait`].
    ///
    /// # `async` shenanigans when using the mirrord operator.
    ///
    /// Here we connect a websocket to the operator created agent, and this connection
    /// might get reset if we don't drive its IO (call `await` on the runtime after the
    /// websocket is up). This is an issue because we start things with `execv`, so we're
    /// kinda out of the whole Rust world of nicely dropping things.
    ///
    /// tl;dr: In `exec_process`, you need to call and `await` either
    /// [`tokio::time::sleep`] or [`tokio::task::yield_now`] after calling this function.
    ///
    /// # Returns
    ///
    /// Returned [`MirrordExecution::environment`] contains everything that the user application
    /// might need, including `INJECTION_ENV_VAR` and [`LayerConfig::RESOLVED_CONFIG_ENV`].
    #[cfg_attr(target_os = "macos", allow(clippy::too_many_arguments))]
    #[tracing::instrument(level = Level::TRACE, skip_all, ret, err(level = Level::DEBUG))]
    pub(crate) async fn start_internal(
        config: &mut LayerConfig,
        // We only need the executable and args on macos, for SIP handling.
        #[cfg(target_os = "macos")] executable: Option<&str>,
        #[cfg(target_os = "macos")] args: Option<&[OsString]>,
        // Whether the caller runs a Lambda target's command under the local runtime adapter, which
        // is then the binary to patch for SIP. `mirrord exec` does, `mirrord ext` can't.
        #[cfg(target_os = "macos")] wraps_lambda: bool,
        progress: &mut ProgressTracker,
        analytics: &mut AnalyticsReporter,
        mirrord_for_ci: Option<&MirrordCi>,
        #[cfg_attr(not(windows), allow(unused_variables))] crash_reporting: CrashReporting,
    ) -> CliResult<Self> {
        let lib_path = extract_library(None, progress, true)?;

        if !config.use_proxy {
            remove_proxy_env();
        }

        // A configured `log_destination` collects every run's lines, so the crash bundle takes
        // the internal proxy log from where it ends now. See #5501.
        #[cfg(windows)]
        let intproxy_log = IntproxyLog {
            start: std::fs::metadata(&config.internal_proxy.log_destination)
                .map(|metadata| metadata.len())
                .unwrap_or(0),
            path: config.internal_proxy.log_destination.to_path_buf(),
        };

        // Spawn agent and intproxy processes, unless MIRRORD_TEST_INTPROXY_ADDR is set and used
        // instead (test-only: skips agent connection and uses an existing intproxy).
        let SpawnedIntproxy {
            mut env_vars,
            child: proxy_process,
            uses_operator,
            share_link,
            remote_args,
            lambda_invocation_port,
        } = match std::env::var(MIRRORD_TEST_INTPROXY_ADDR) {
            Ok(addr) => Self::setup_existing_intproxy(addr, config)?,
            _ => {
                Self::spawn_agent_and_intproxy(config, progress, analytics, mirrord_for_ci).await?
            }
        };

        #[cfg(target_os = "macos")]
        {
            env_vars.insert(
                "MIRRORD_MACOS_ARM64_LIBRARY".to_owned(),
                extract_arm64(progress, true)?.to_string_lossy().into(),
            );

            // Fixes <https://github.com/metalbear-co/mirrord/issues/1745>
            // by disabling the fork safety check in the Objective-C runtime.
            env_vars.insert(
                "OBJC_DISABLE_INITIALIZE_FORK_SAFETY".to_owned(),
                "YES".to_owned(),
            );
        }

        let lib_path = lib_path.to_string_lossy().into_owned();
        #[cfg(unix)]
        {
            // Set LD_PRELOAD/DYLD_INSERT_LIBRARIES
            // If already exists, we append.
            if let Ok(v) = std::env::var(INJECTION_ENV_VAR) {
                env_vars.insert(INJECTION_ENV_VAR.to_owned(), format!("{v}:{lib_path}"))
            } else {
                env_vars.insert(INJECTION_ENV_VAR.to_owned(), lib_path)
            };
        }
        #[cfg(windows)]
        let crash_monitor = {
            env_vars.insert(MIRRORD_LAYER_FILE_ENV.to_owned(), lib_path);
            if crash_reporting.configure_environment(&mut env_vars) {
                Self::spawn_crash_monitor(&mut env_vars, &intproxy_log).await
            } else {
                None
            }
        };

        let patched_path = {
            #[cfg(not(target_os = "macos"))]
            {
                None
            }
            #[cfg(target_os = "macos")]
            {
                match rosetta_fallbacks_path() {
                    Ok(path) => {
                        env_vars.insert(
                            MIRRORD_ROSETTA_FALLBACKS_PATH_ENV.to_owned(),
                            path.to_string_lossy().into_owned(),
                        );
                    }
                    Err(error) => progress.warning(&format!(
                        "Rosetta fallback reporting is disabled because its data path could not be determined: {error}"
                    )),
                }

                let log_info =
                    config
                        .experimental
                        .sip_log_destination
                        .as_ref()
                        .map(|log_destination| mirrord_sip::SipLogInfo {
                            log_destination,
                            args,
                            load_type: None,
                        });
                if config.experimental.sip_utils {
                    extract_sip_binaries(
                        &MIRRORD_BINARIES_DIR_PATH_BUF,
                        &compressed_sip_binaries(),
                    )?;
                }

                // A Lambda target runs this binary as the local runtime adapter in front of the
                // user's command, so this binary is the one that has to load the layer. The
                // adapter's own spawn of the user's command is patched by the layer's exec hooks.
                let lambda_runtime = lambda_invocation_port
                    .filter(|_| wraps_lambda)
                    .map(|_| std::env::current_exe())
                    .transpose()
                    .map_err(CliError::CliPathError)?;
                let executable = lambda_runtime
                    .as_deref()
                    .map(|path| path.to_str())
                    .unwrap_or(executable);

                let result = executable
                    .and_then(|exe| {
                        sip_patch(
                            exe,
                            SipPatchOptions {
                                patch: &config
                                    .sip_binaries
                                    .clone()
                                    .map(|x| x.to_vec())
                                    .unwrap_or_default(),
                                skip: &config.skip_sip,
                                sip_binaries_dir: config
                                    .experimental
                                    .sip_utils
                                    .then(|| MIRRORD_BINARIES_DIR_PATH_BUF.as_path()),
                            },
                            log_info,
                        )
                        .transpose() // We transpose twice to propagate a possible error out of this
                        // closure.
                    })
                    .transpose()
                    .inspect_err(|sip_error| {
                        // we can't recover from hitting the fd limit, so we have to exit fully
                        if let SipError::TooManyFilesOpen(..) = sip_error {
                            panic!("mirrord failed to patch SIP with: {}", sip_error);
                        }
                    })?;

                if let Some(fallback) = result
                    .as_ref()
                    .and_then(|result| result.x64_fallback.as_ref())
                {
                    progress.warning(&format!(
                        "The protected system binary `{}` is missing from mirrord's native macOS bundle. This run requires Rosetta. Run `mirrord diagnose sip-report` to send a report to the mirrord team.",
                        fallback.display(),
                    ));
                    env_vars.insert(
                        MIRRORD_SIP_X64_FALLBACK_ENV.to_owned(),
                        fallback.to_string_lossy().into_owned(),
                    );
                }

                result.map(|result| result.path_string())
            }
        };

        Ok(Self {
            environment: env_vars,
            child: proxy_process,
            #[cfg(windows)]
            crash_monitor,
            patched_path,
            env_to_unset: config
                .feature
                .env
                .unset
                .clone()
                .map(|unset| unset.to_vec())
                .unwrap_or_default(),
            uses_operator,
            share_link,
            remote_args,
            lambda_invocation_port,
        })
    }

    /// Spawns the per-session crash-dump monitor and forwards its endpoint to the layers.
    ///
    /// This is best-effort. Any failure leaves the monitor endpoint unset, and the layers fall back
    /// to their in-process dump. The monitor process inherits this process's environment, so it
    /// reads the full-memory-dump flag from there. It and the layers get the log path from
    /// [`this_session_log_directory`], and the monitor appends its own lines to the CLI's log.
    #[cfg(windows)]
    async fn spawn_crash_monitor(
        env_vars: &mut HashMap<String, String>,
        intproxy_log: &IntproxyLog,
    ) -> Option<Child> {
        let mut command = resolve_tokio_command(std::env::current_exe().ok()?);
        // No `kill_on_drop`: the monitor must outlive this CLI while a crash dialog is on screen.
        // It self-exits when it sees the root (this process) die — see
        // `monitor::watch_root`.
        command
            .arg("crash-monitor")
            .arg("--root-pid")
            .arg(std::process::id().to_string())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .stdin(std::process::Stdio::null());

        let log_path_var = mirrord_layer_lib::logging::MIRRORD_LAYER_LOG_PATH;
        if let Some((dir, ephemeral)) = this_session_log_directory() {
            command.env(log_path_var, dir);
            if *ephemeral {
                command.env(MIRRORD_CRASH_EPHEMERAL_DIR, "1");
            }
            env_vars.insert(log_path_var.to_owned(), dir.clone());
        }
        if let Some(cli_log) = crate::logging::cli_log_file() {
            command.arg("--log-file").arg(cli_log);
        }
        command
            .arg("--intproxy-log")
            .arg(&intproxy_log.path)
            .arg("--intproxy-log-start")
            .arg(intproxy_log.start.to_string());

        let mut child = command
            .spawn()
            .inspect_err(|error| tracing::warn!(%error, "failed to spawn crash monitor"))
            .ok()?;

        // The monitor prints its bound address on its first stdout line.
        let stdout = child.stdout.take()?;
        let address_line = BufReader::new(stdout).lines().next_line().await.ok()??;
        let address: SocketAddr = address_line.trim().parse().ok()?;

        env_vars.insert(MIRRORD_LAYER_CRASH_MONITOR_ADDR.into(), address.to_string());
        tracing::debug!(%address, "crash monitor ready");

        Some(child)
    }

    /// Makes the agent connection and starts the external proxy child process.
    ///
    /// The external proxy will be used by the internal proxy to talk to the agent.
    ///
    /// # Returns
    ///
    /// Returns the proxy handle as well as the external proxy address.
    /// The address should be accessible from the internal proxy sidecar.
    ///
    /// Returned [`MirrordExecution::environment`] contains *only* remote environment and
    /// [`MIRRORD_LAYER_TARGET_CONTAINER_PORTS`].
    #[tracing::instrument(level = Level::DEBUG, skip_all)]
    pub(crate) async fn start_external(
        config: &mut LayerConfig,
        progress: &mut ProgressTracker,
        analytics: &mut AnalyticsReporter,
        tls: Option<&SecureChannelSetup>,
        mirrord_for_ci: Option<&MirrordCi>,
    ) -> CliResult<(Self, SocketAddr)> {
        if config.share {
            return Err(LocalShareError::UnsupportedContainer.into());
        }

        if !config.use_proxy {
            remove_proxy_env();
        }

        let branch_name = GIT_BRANCH.clone();

        let mirrord_up = MirrordUp::from_env();
        let ConnectData {
            connect_info,
            connector,
            api_version,
            target_container_ports,
        } = create_and_connect(
            config,
            progress,
            analytics,
            branch_name,
            mirrord_for_ci,
            mirrord_up.as_ref(),
        )
        .await
        .inspect_err(|error| analytics.set_error(error.connect_analytics_error()))?;

        let mut client = connect_client(config, connector, progress).await?;

        let mut env_vars = if config.feature.env.load_from_process.unwrap_or(false) {
            Default::default()
        } else {
            Self::fetch_env_vars(config, &mut client)
                .await
                .inspect_err(|_| analytics.set_error(AnalyticsError::EnvFetch))?
        };
        env_vars.insert(
            MIRRORD_LAYER_TARGET_CONTAINER_PORTS.to_owned(),
            target_container_ports.iter().join(","),
        );

        // The copies would live on this machine, where the user process cannot reach them: it runs
        // inside a container, with a filesystem of its own.
        if config.feature.fs.prefetch.take().is_some() {
            progress.warning(
                "`feature.fs.prefetch` is not supported when running in a container, \
                 and will be ignored.",
            );
        }

        let encoded_config = config.encode()?;

        let mut proxy_command =
            resolve_tokio_command(std::env::current_exe().map_err(CliError::CliPathError)?);
        proxy_command
            .arg("extproxy")
            // Start of debug args. Don't add real args after this point,
            // `_debug_args` Clap field will swallow them.
            .arg("--extproxy-log-destination")
            .arg(config.external_proxy.log_destination.as_os_str())
            .arg("--intproxy-log-destination")
            .arg(config.internal_proxy.log_destination.as_os_str())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .stdin(std::process::Stdio::null())
            .env_remove(MIRRORD_CI_API_KEY)
            .env(
                AGENT_CONNECT_INFO_ENV_KEY,
                serde_json::to_string(&connect_info)?,
            )
            .env(MIRRORD_KUBE_VERSION_MAJOR_ENV, api_version.0.to_string())
            .env(MIRRORD_KUBE_VERSION_MINOR_ENV, api_version.1.to_string())
            .env(LayerConfig::RESOLVED_CONFIG_ENV, &encoded_config);

        if let Some(tls) = tls {
            proxy_command.env(MIRRORD_EXTPROXY_TLS_SETUP_PEM, tls.server_pem());
        }

        let mut proxy_process = proxy_command.spawn().map_err(|e| {
            CliError::InternalProxySpawnError(format!("failed to spawn child process: {e}"))
        })?;

        let stderr = proxy_process.stderr.take().expect("stderr was piped");
        let _stderr_guard = watch_stderr(stderr, progress).await;

        let stdout = proxy_process.stdout.take().expect("stdout was piped");

        let proxy_addr: SocketAddr = BufReader::new(stdout)
            .lines()
            .next_line()
            .await
            .map_err(|e| {
                CliError::InternalProxySpawnError(format!("failed to read proxy stdout: {e}"))
            })?
            .ok_or_else(|| {
                CliError::InternalProxySpawnError(
                    "proxy did not print port number to stdout".to_owned(),
                )
            })?
            .parse()
            .map_err(|e| {
                CliError::InternalProxySpawnError(format!(
                    "failed to parse port number printed by proxy: {e}"
                ))
            })?;

        let execution = Self {
            environment: env_vars,
            child: Some(proxy_process),
            #[cfg(windows)]
            crash_monitor: None,
            patched_path: None,
            env_to_unset: config
                .feature
                .env
                .unset
                .clone()
                .map(|unset| unset.to_vec())
                .unwrap_or_default(),
            uses_operator: connect_info.is_operator(),
            share_link: None,
            remote_args: RemoteArgs::default(),
            lambda_invocation_port: None,
        };

        Ok((execution, proxy_addr))
    }

    /// Sets up environment for using an already-running internal proxy.
    ///
    /// Expects `MIRRORD_TEST_INTPROXY_ADDR` to be a valid socket address, encodes the
    /// resolved config, and returns env vars that point the layer at the given proxy.
    /// No proxy process is spawned, and no agent or operator is involved.
    #[tracing::instrument(level = Level::TRACE, skip_all)]
    fn setup_existing_intproxy(
        raw_intproxy_addr: String,
        config: &mut LayerConfig,
    ) -> CliResult<SpawnedIntproxy> {
        let intproxy_address: SocketAddr = raw_intproxy_addr.parse().map_err(|e| {
            CliError::InternalProxySpawnError(format!(
                "invalid {MIRRORD_TEST_INTPROXY_ADDR} value: {e}"
            ))
        })?;
        debug!("{MIRRORD_TEST_INTPROXY_ADDR} was set, Using existing intproxy {intproxy_address}");

        let mut env_vars: HashMap<String, String> = Default::default();
        env_vars.insert(LayerConfig::RESOLVED_CONFIG_ENV.into(), config.encode()?);
        env_vars.insert(
            MIRRORD_LAYER_INTPROXY_ADDR.into(),
            intproxy_address.to_string(),
        );
        Ok(SpawnedIntproxy {
            env_vars,
            child: None,
            uses_operator: false,
            share_link: None,
            remote_args: RemoteArgs::default(),
            lambda_invocation_port: None,
        })
    }

    /// Spawns the agent and the internal proxy, then returns env vars for the layer.
    ///
    /// Establishes the agent connection, validates config against agent capabilities,
    /// fetches remote env vars (unless configured to load from process), and starts the
    /// internal proxy as a child process.
    #[mirrord_macros::boxed_future]
    #[tracing::instrument(level = Level::TRACE, skip_all)]
    async fn spawn_agent_and_intproxy(
        config: &mut LayerConfig,
        progress: &mut ProgressTracker,
        analytics: &mut AnalyticsReporter,
        mirrord_for_ci: Option<&MirrordCi>,
    ) -> CliResult<SpawnedIntproxy> {
        let branch_name = GIT_BRANCH.clone();
        let mirrord_up = MirrordUp::from_env();
        let ConnectData {
            connect_info,
            connector,
            api_version,
            target_container_ports,
        } = create_and_connect(
            config,
            progress,
            analytics,
            branch_name,
            mirrord_for_ci,
            mirrord_up.as_ref(),
        )
        .await
        .inspect_err(|error| analytics.set_error(error.connect_analytics_error()))?;

        let share_link = match &connect_info {
            AgentConnectInfo::Operator(session) if config.share => {
                Some(read_share_link(config, session).await?)
            }
            _ => None,
        };

        // Only a serverless target's agent runs inside the target, where the Lambda layer sets
        // the variable.
        let may_be_lambda = matches!(connector, AgentConnector::SessionsManager(_));
        let mut client = connect_client(config, connector, progress).await?;

        config
            .feature
            .network
            .incoming
            .ensure_usable_with(client.protocol_version(), config.shared_session_key())?;

        let mut env_vars = if config.feature.env.load_from_process.unwrap_or(false) {
            Default::default()
        } else {
            Self::fetch_env_vars(config, &mut client)
                .await
                .inspect_err(|_| analytics.set_error(AnalyticsError::EnvFetch))?
        };
        let remote_args = Self::remote_args(config, &mut client, progress)
            .await
            .inspect_err(|_| analytics.set_error(AnalyticsError::EnvFetch))?;
        let lambda_invocation_port = if may_be_lambda {
            Self::lambda_invocation_port(config, &mut client)
                .await
                .inspect_err(|_| analytics.set_error(AnalyticsError::EnvFetch))?
        } else {
            None
        };
        env_vars.insert(
            MIRRORD_LAYER_TARGET_CONTAINER_PORTS.to_owned(),
            target_container_ports.iter().join(","),
        );

        // Prefetching happens before the internal proxy and the user process start.
        #[cfg(unix)]
        let prefetch_guard = match config.feature.fs.prefetch.as_deref() {
            Some(prefetch) if config.feature.fs.is_active() => {
                let timeout = Duration::from_secs(config.feature.fs.prefetch_timeout);
                let directory =
                    crate::prefetch::prefetch_remote_paths(&client, prefetch, timeout, progress)
                        .await?;

                env_vars.insert(
                    mirrord_config::MIRRORD_FS_PREFETCH_DIR.into(),
                    directory.display().to_string(),
                );

                // Held here until the internal proxy is up and takes over, so that failing to
                // start it does not leave copies of the target's files behind.
                Some(crate::prefetch::PrefetchedFilesGuard::new(directory))
            }
            _ => None,
        };

        let encoded_config = config.encode()?;

        let mut proxy_command =
            resolve_tokio_command(std::env::current_exe().map_err(CliError::CliPathError)?);
        proxy_command.arg("intproxy");

        if let Some(mirrord_for_ci) = mirrord_for_ci {
            proxy_command
                .arg("--mirrord-for-ci")
                .arg(mirrord_for_ci.session_dir());
        }

        proxy_command
            // Start of debug args. Don't add real args after this point,
            // `_debug_args` Clap field will swallow them.
            .arg("--log-destination")
            .arg(config.internal_proxy.log_destination.as_os_str())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .env_remove(MIRRORD_CI_API_KEY)
            .env(LayerConfig::RESOLVED_CONFIG_ENV, &encoded_config);

        proxy_command
            .env(
                AGENT_CONNECT_INFO_ENV_KEY,
                serde_json::to_string(&connect_info)?,
            )
            .env(MIRRORD_KUBE_VERSION_MAJOR_ENV, api_version.0.to_string())
            .env(MIRRORD_KUBE_VERSION_MINOR_ENV, api_version.1.to_string());

        #[cfg(unix)]
        if let Some(directory) = prefetch_guard.as_ref().map(|guard| guard.path()) {
            proxy_command.env(mirrord_config::MIRRORD_FS_PREFETCH_DIR, directory);
        }

        // Use the operator session ID when available, otherwise preserve the sessions-manager
        // session ID chosen during connection setup or fall back to a local UUID.
        let session_id = match &connect_info {
            AgentConnectInfo::Operator(session) => format!("{:X}", session.id()),
            AgentConnectInfo::SessionsManager(connect_info)
            | AgentConnectInfo::OperatorSessionsManager(connect_info) => {
                connect_info.user_session_id.clone()
            }
            _ => uuid::Uuid::new_v4().to_string(),
        };
        proxy_command.env("MIRRORD_SESSION_ID", &session_id);
        progress.info(&format!("session ID: {session_id}"));

        #[cfg(unix)]
        unsafe {
            proxy_command.pre_exec(|| reparent_to_init().map_err(Into::into));
        }

        let mut proxy_process = proxy_command.spawn().map_err(|e| {
            CliError::InternalProxySpawnError(format!("failed to spawn child process: {e}"))
        })?;

        let stderr = proxy_process.stderr.take().expect("stderr was piped");
        let _stderr_guard = watch_stderr(stderr, progress).await;

        let stdout = proxy_process.stdout.take().expect("stdout was piped");

        // Windows-Compatibility: this wait hangs after agent EnvVarsResponse
        //  Skipping it works around the issue.
        #[cfg(unix)]
        {
            // The pre_exec(reparent_to_init) causes the process to fork and our immediate
            // child promptly exits (which is what we wait for here),
            // reparenting our (now former) grandchild to init.
            // This should *never* fail, see https://man7.org/linux/man-pages/man2/wait.2.html for
            // reference.
            proxy_process.wait().await.unwrap();
        }

        let intproxy_address: SocketAddr = BufReader::new(stdout)
            .lines()
            .next_line()
            .await
            .map_err(|e| {
                CliError::InternalProxySpawnError(format!("failed to read proxy stdout: {e}"))
            })?
            .ok_or_else(|| {
                CliError::InternalProxySpawnError(
                    "proxy did not print port number to stdout".to_owned(),
                )
            })?
            .parse()
            .map_err(|e| {
                CliError::InternalProxySpawnError(format!(
                    "failed to parse port number printed by proxy: {e}"
                ))
            })?;

        // The internal proxy is up, so its own guard owns the copies from here on. This process
        // has to let go of them: the IDE flow returns from here normally while the session carries
        // on, and a guard still held would delete the copies out from under it.
        #[cfg(unix)]
        if let Some(guard) = prefetch_guard {
            guard.release();
        }

        env_vars.insert(LayerConfig::RESOLVED_CONFIG_ENV.into(), encoded_config);
        env_vars.insert(
            MIRRORD_LAYER_INTPROXY_ADDR.into(),
            intproxy_address.to_string(),
        );

        Ok(SpawnedIntproxy {
            env_vars,
            child: Some(proxy_process),
            uses_operator: connect_info.is_operator(),
            share_link,
            remote_args,
            lambda_invocation_port,
        })
    }

    /// The target task's arguments, `argv[1..]`, when `mirrord up` asked for them with
    /// [`APPEND_REMOTE_ARGV_ENV`].
    ///
    /// The workload companion serves the task's command line as [`APP_ARGV_ENV`], which
    /// [`LayerConfig::sanitize_remote_env`] keeps out of the application's environment, so it is
    /// asked for on its own, unaffected by the `feature.env` settings. A task whose companion
    /// serves no command line gets nothing appended, with a warning that gives the companion's
    /// reason ([`APP_ARGV_ERROR_ENV`]). The arguments can carry secrets, so neither they nor the
    /// variable's value are logged.
    async fn remote_args<P: Progress>(
        config: &LayerConfig,
        connection: &mut MirrordClient,
        progress: &P,
    ) -> CliResult<RemoteArgs> {
        if std::env::var_os(APPEND_REMOTE_ARGV_ENV).is_none() {
            return Ok(RemoteArgs::default());
        }

        let communication_timeout =
            Duration::from_secs(config.agent.communication_timeout.unwrap_or(30).into());
        let mut served = Self::get_remote_env(
            connection,
            HashSet::new(),
            HashSet::from([APP_ARGV_ENV.to_owned(), APP_ARGV_ERROR_ENV.to_owned()]),
            communication_timeout,
        )
        .await?;

        match served
            .remove(APP_ARGV_ENV)
            .map(|argv| serde_json::from_str::<Vec<String>>(&argv))
        {
            Some(Ok(argv)) => Ok(RemoteArgs(argv.into_iter().skip(1).collect())),
            Some(Err(_)) => {
                progress.warning(
                    "the task's command line is not a JSON array of strings, so its arguments \
                     are not appended to the command",
                );
                Ok(RemoteArgs::default())
            }
            None => {
                progress.warning(&match served.remove(APP_ARGV_ERROR_ENV) {
                    Some(reason) => format!(
                        "the task's arguments are not appended to the command, because {reason}"
                    ),
                    None => "the task's mirrord companion doesn't serve its command line, so its \
                             arguments are not appended to the command. Update the mirrord \
                             companion of the task to get them."
                        .to_owned(),
                });
                Ok(RemoteArgs::default())
            }
        }
    }

    /// The port an AWS Lambda target's invocations come on, or [`None`] for any other target.
    ///
    /// The agent of a Lambda function runs inside it, started by the mirrord layer, which sets
    /// [`lambda::INVOCATION_PORT_ENV`] on it. The variable is asked for on its own, because the
    /// `feature.env` settings may keep it out of the application's environment.
    async fn lambda_invocation_port(
        config: &LayerConfig,
        connection: &mut MirrordClient,
    ) -> CliResult<Option<NonZeroU16>> {
        let communication_timeout =
            Duration::from_secs(config.agent.communication_timeout.unwrap_or(30).into());
        let port = Self::get_remote_env(
            connection,
            HashSet::new(),
            HashSet::from([lambda::INVOCATION_PORT_ENV.to_owned()]),
            communication_timeout,
        )
        .await?
        .remove(lambda::INVOCATION_PORT_ENV);

        Ok(port.and_then(|port| {
            port.parse()
                .inspect_err(
                    |error| tracing::warn!(%error, "Ignoring an invalid Lambda invocation port"),
                )
                .ok()
        }))
    }

    /// Construct filter and retrieve remote environment from the connected agent using
    /// `MirrordExecution::get_remote_env`.
    #[mirrord_macros::boxed_future]
    async fn fetch_env_vars(
        config: &LayerConfig,
        connection: &mut MirrordClient,
    ) -> CliResult<HashMap<String, String>> {
        let (env_vars_exclude, env_vars_include) = match (
            config
                .feature
                .env
                .exclude
                .clone()
                .map(|exclude| exclude.join(";")),
            config
                .feature
                .env
                .include
                .clone()
                .map(|include| include.join(";")),
        ) {
            (Some(..), Some(..)) => {
                return Err(CliError::ConfigError(ConfigError::Conflict(
                    "cannot use both `include` and `exclude` filters for environment variables"
                        .to_owned(),
                )));
            }
            (Some(exclude), None) => (HashSet::from(EnvVars(exclude)), HashSet::new()),
            (None, Some(include)) => (HashSet::new(), HashSet::from(EnvVars(include))),
            (None, None) => (HashSet::new(), HashSet::from(EnvVars("*".to_owned()))),
        };

        let env_vars = if !env_vars_exclude.is_empty() || !env_vars_include.is_empty() {
            let communication_timeout =
                Duration::from_secs(config.agent.communication_timeout.unwrap_or(30).into());

            Self::get_remote_env(
                connection,
                env_vars_exclude,
                env_vars_include,
                communication_timeout,
            )
            .await?
        } else {
            Default::default()
        };

        Self::program_env(config, env_vars)
    }

    /// The environment the program gets of the session: `env_vars`, the pod's, without what can't
    /// work outside the pod, and then the user's env file, mapping and overrides.
    ///
    /// The pod's values are cleaned before the user's are applied, so a variable the user sets
    /// survives a drop that the pod's own value of it doesn't.
    fn program_env(
        config: &LayerConfig,
        mut env_vars: HashMap<String, String>,
    ) -> CliResult<HashMap<String, String>> {
        config.sanitize_remote_env(&mut env_vars);
        // Debugged or not: a pod's own ports name sockets inside the pod, which no local runtime
        // can reach, and one with `suspend` keeps it paused for good. A debugged program's
        // runtimes pause on the port `mirrord up` serves instead.
        dotnet_ports::drop_remote(&mut env_vars);

        if let Some(file) = &config.feature.env.env_file {
            let envs_from_file = dotenvy::from_path_iter(file)
                .and_then(|iter| iter.collect::<Result<Vec<_>, _>>())
                .map_err(|error| CliError::EnvFileAccessError(file.clone(), error))?;

            env_vars.extend(envs_from_file);
        }

        if let Some(mapping) = config.feature.env.mapping.clone() {
            env_vars = EnvVarsRemapper::new(mapping, env_vars)
                .expect("Failed creating regex, this should've been caught when verifying config!")
                .remapped();
        }

        if let Some(overrides) = &config.feature.env.r#override {
            env_vars.extend(overrides.iter().map(|(k, v)| (k.clone(), v.clone())));
        }

        Ok(env_vars)
    }

    /// Retrieve remote environment from the connected agent.
    ///
    /// Retries within `timeout` on retryable failures (lost connection, or a `can_retry` agent
    /// error such as the agent being respun); see [`MirrordClientRetry`].
    #[tracing::instrument(level = Level::TRACE, skip_all)]
    async fn get_remote_env(
        connection: &mut MirrordClient,
        env_vars_filter: HashSet<String>,
        env_vars_select: HashSet<String>,
        timeout: Duration,
    ) -> CliResult<HashMap<String, String>> {
        connection
            .make_request_retry(
                GetEnvVarsRequest {
                    env_vars_filter,
                    env_vars_select,
                },
                timeout,
            )
            .await
            .map(|r| r.0)
            .map_err(Into::into)
    }

    /// Wait for the internal proxy to exit.
    /// Required when called from extension since sometimes the extension
    /// cleans up the process when the parent process exits, so we need the parent to stay alive
    /// while the internal proxy is running.
    /// See <https://github.com/metalbear-co/mirrord/issues/1211>
    ///
    /// On Unix `child` is the intermediate process that `reparent_to_init` lets exit right after
    /// the fork, and it was already awaited, so this returns at once and the share link check
    /// below only catches a failed internal proxy on Windows.
    pub(crate) async fn wait(mut self) -> CliResult<()> {
        if let Some(child) = self.child.as_mut() {
            let status = child
                .wait()
                .await
                .map_err(CliError::InternalProxyWaitError)?;
            if self.share_link.is_some() && status.success().not() {
                return Err(LocalShareError::ProxyExit(status).into());
            }
        }

        Ok(())
    }
}

/// The session's log directory, as the crash monitor and every layer of the session get it, and
/// whether mirrord made it for this session.
///
/// The monitor bundles a layer's log by its name inside this directory, so both have to mean the
/// same directory. A relative path does not: each process resolves it against its own working
/// directory, and a process the session launches may run in another one than the monitor's. So
/// the user's setting is made absolute here, against the CLI's working directory, and every
/// process inherits that one value.
///
/// When the user set no log path, it is a fresh directory under the system temp directory, so
/// layer logs always exist to bundle on a crash. The monitor removes it on a clean exit; a crash
/// keeps the bundle.
///
/// # Arguments
///
/// * `configured` - the user's `MIRRORD_LAYER_LOG_PATH`, when set.
///
/// # Returns
///
/// The directory and whether it is ephemeral, or `None` when the setting cannot be made absolute
/// or the directory cannot be created. The setting, if any, is then left as the user gave it.
#[cfg(windows)]
fn session_log_directory(configured: Option<&OsStr>) -> Option<(String, bool)> {
    if let Some(configured) = configured {
        let absolute = std::path::absolute(configured).ok()?;
        return absolute
            .into_os_string()
            .into_string()
            .ok()
            .map(|dir| (dir, false));
    }

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir()
        .join("mirrord")
        .join(format!("session-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).ok()?;
    Some((dir.to_string_lossy().into_owned(), true))
}

/// [`session_log_directory`] for this run: made by the first caller, and the same for every
/// later one.
///
/// The CLI opens its own log there when tracing starts, long before it spawns the crash monitor,
/// and both have to name one directory.
#[cfg(windows)]
pub(crate) fn this_session_log_directory() -> Option<&'static (String, bool)> {
    static DIRECTORY: OnceLock<Option<(String, bool)>> = OnceLock::new();
    DIRECTORY
        .get_or_init(|| {
            session_log_directory(
                std::env::var_os(mirrord_layer_lib::logging::MIRRORD_LAYER_LOG_PATH).as_deref(),
            )
        })
        .as_ref()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use mirrord_config::{LayerConfig, config::ConfigContext};
    use mirrord_debug_hold::env::dotnet_ports::DOTNET_DIAGNOSTIC_PORTS;
    use rstest::rstest;

    use super::{CrashReporting, MIRRORD_LAYER_CRASH_REPORTING, MirrordExecution};
    use crate::process_env;

    /// A pod's diagnostic ports reach no session's program, debugged or not: they name sockets
    /// inside the pod, and one with `suspend` keeps the runtime paused for good. The user's own
    /// value stays, whether it's set where `exec` runs or in the config's `env.override`.
    ///
    /// This test's process carries no debug request, so it's a Run session.
    #[rstest]
    #[case::unset_by_the_user(None, None, None)]
    #[case::set_where_exec_runs(Some("my-tool,nosuspend"), None, Some("my-tool,nosuspend"))]
    #[case::overridden_in_the_config(None, Some("my-tool"), Some("my-tool"))]
    fn a_run_session_drops_only_the_pods_diagnostic_ports(
        #[case] local: Option<&str>,
        #[case] overridden: Option<&str>,
        #[case] expected: Option<&str>,
    ) {
        let mut config = LayerConfig::resolve(&mut ConfigContext::default().strict_env(true))
            .expect("the default config resolves");
        config.feature.env.r#override = overridden
            .map(|value| HashMap::from([(DOTNET_DIAGNOSTIC_PORTS.to_owned(), value.to_owned())]));
        let pod = HashMap::from([
            (DOTNET_DIAGNOSTIC_PORTS.to_owned(), "x,suspend".to_owned()),
            ("DOTNET_gcServer".to_owned(), "1".to_owned()),
        ]);

        let session = MirrordExecution::program_env(&config, pod).expect("no env file to read");
        let program = crate::compose_exec_environment(
            process_env::from_entries(
                local.map(|value| (DOTNET_DIAGNOSTIC_PORTS, value.to_owned())),
            ),
            &session,
            &[],
        );

        assert_eq!(
            process_env::get(&program, DOTNET_DIAGNOSTIC_PORTS),
            expected
        );
        assert_eq!(
            process_env::get(&program, "DOTNET_gcServer"),
            Some("1"),
            "the rest of the pod's environment stays"
        );
    }

    /// A relative log path names a different directory in every working directory, so the
    /// session's processes get it made absolute against the CLI's, and an absolute one as is.
    #[cfg(windows)]
    #[test]
    fn a_relative_log_path_is_made_absolute_for_the_session() {
        let (relative, ephemeral) =
            super::session_log_directory(Some("logs".as_ref())).expect("a directory");
        assert_eq!(
            std::path::PathBuf::from(relative),
            std::env::current_dir().expect("cwd").join("logs")
        );
        assert!(!ephemeral, "the user's directory is never removed");

        let given = std::env::temp_dir().join("mirrord-logs");
        let (absolute, _) =
            super::session_log_directory(Some(given.as_os_str())).expect("a directory");
        assert_eq!(std::path::PathBuf::from(absolute), given);
    }

    #[test]
    fn crash_reporting_configures_layer_environment() {
        let mut env = HashMap::new();

        assert!(!CrashReporting::Disabled.configure_environment(&mut env));
        assert_eq!(
            env.get(MIRRORD_LAYER_CRASH_REPORTING).map(String::as_str),
            Some("false")
        );

        assert!(CrashReporting::Enabled.configure_environment(&mut env));
        assert_eq!(
            env.get(MIRRORD_LAYER_CRASH_REPORTING).map(String::as_str),
            Some("true")
        );
    }
}
