use std::{borrow::Cow, ffi::NulError, io, num::ParseIntError, path::PathBuf, process::ExitStatus};

use kube::{self, Error, client::AuthError};
use miette::Diagnostic;
use mirrord_analytics::AnalyticsError;
use mirrord_auth::error::{ApiKeyError, CredentialStoreError};
use mirrord_config::config::ConfigError;
use mirrord_console::error::ConsoleError;
use mirrord_intproxy::{
    agent_conn::{AgentConnectionError, ConnectionTlsError},
    error::ProxyStartupError,
};
use mirrord_kube::{api::kubernetes::KubeEnvironment, error::KubeApiError};
use mirrord_mcp::McpError;
use mirrord_operator::{
    client::{
        access::OperatorAccessError,
        error::{HttpError, OperatorApiError, OperatorOperation},
        preview_sync::PreviewSyncError,
    },
    crd::{
        NewOperatorFeature,
        preview::{PreviewPodLogs, PreviewSyncConfigError},
    },
    share::LOCAL_SHARE_REJECTED_REASON,
    sso::LoginExpired,
    types::{PaidFeatureGate, RequiredPlan},
};
use mirrord_progress::messages::AGENT_OPERATOR_HINT;
use mirrord_protocol_io::ProtocolError;
use mirrord_tls_util::SecureChannelError;
use mirrord_vpn::error::VpnError;
use reqwest::StatusCode;
use thiserror::Error;

#[cfg(not(target_os = "windows"))]
use crate::no_layer::NoLayer;
use crate::{
    ci::error::CiError,
    container::{CommandDisplay, IntproxySidecarError},
    data::{GlobalConfigError, auth_store::ActiveLoginError},
    dump::DumpSessionError,
    fix::FixKubeconfigError,
    kube::{ConfigSource, RunKubeEnvironment, RunNamespace, take_run_kube_environment},
    login::LoginError,
    operator::OperatorInstallError,
    port_forward::PortForwardError,
    profile::ProfileError,
    tui::TuiCliError,
    ui::UiCliError,
    up::UpCliError,
};

pub(crate) type CliResult<T, E = CliError> = core::result::Result<T, E>;

pub(crate) const GENERAL_HELP: &str = r#"

- If you're still stuck:

>> Please open a new bug report at https://github.com/metalbear-co/mirrord/issues/new/choose

>> Or join our Slack https://metalbear.com/slack and request help in #mirrord-help

>> Or email us at hi@metalbear.com

"#;

/// Renders captured preview pod output for the tail of an error message, empty when there is
/// nothing to show.
///
/// Pods that printed nothing are dropped: a header over an empty block reads like the log was
/// lost, when the point is that the container died before saying anything.
pub(crate) fn format_preview_logs(logs: &[PreviewPodLogs]) -> String {
    let rendered = logs
        .iter()
        .filter(|entry| !entry.logs.trim().is_empty())
        .map(|entry| {
            let location = match &entry.cluster {
                Some(cluster) => format!("{cluster}/{}/{}", entry.pod, entry.container),
                None => format!("{}/{}", entry.pod, entry.container),
            };

            format!("[{location}]\n{}", entry.logs.trim_end())
        })
        .collect::<Vec<_>>()
        .join("\n\n");

    if rendered.is_empty() {
        return String::new();
    }

    format!("\n\nlast output from the preview pods:\n\n{rendered}")
}

pub(crate) const GENERAL_BUG: &str = r#"This is a bug. Please report it in our Slack or GitHub repository.

>> Please open a new bug report at https://github.com/metalbear-co/mirrord/issues/new/choose

>> Or join our Slack https://metalbear.com/slack and request help in #mirrord-help

>> Or email us at hi@metalbear.com

"#;

const CONTAINER_HOST_PROXY_HELP: &str = r#"The sidecar container could not reach mirrord's external proxy on the host.

Set `external_proxy.host_ip` to `0.0.0.0` and set `container.override_host_ip` to the host address that is reachable from containers.

To find that address:

Docker:
>> docker run --rm alpine sh -c 'getent hosts host.docker.internal || nslookup host.docker.internal'

Podman:
>> podman run --rm alpine sh -c 'getent hosts host.containers.internal || cat /etc/hosts'
- If that name is unavailable, retry with:
>> podman run --rm --add-host host.containers.internal:host-gateway alpine sh -c 'getent hosts host.containers.internal || cat /etc/hosts'

Then use the IP from that output as `container.override_host_ip`.

"#;

const CONTAINER_TLS_PEM_ACCESS_HELP: &str = r#"The sidecar container could not read the TLS PEM file mounted for communication with mirrord's external proxy.

If you are running Podman through `distrobox-host-exec`, try one of the following in your mirrord TOML config:

- Disable TLS for the local external proxy connection:
>> [external_proxy]
>> tls_enable = false

- Mount the TLS PEM outside `/opt/mirrord`:
>> [container]
>> cli_tls_path = "/tmp/mirrord-tls.pem"

- If this is caused by SELinux labeling, disable labeling for the sidecar container:
>> [container]
>> cli_extra_args = ["--security-opt", "label=disable"]

"#;

/// Errors that can occur when executing the `mirrord container` command.
#[derive(Debug, Error, Diagnostic)]
pub(crate) enum ContainerError {
    #[error("Failed to prepare TLS setup for mirrord proxies: {0}")]
    #[diagnostic(help("{GENERAL_BUG}"))]
    ProxyTlsSetup(#[from] SecureChannelError),

    #[error("Failed to start mirrord internal proxy sidecar container: {0}")]
    #[diagnostic(help("{GENERAL_BUG}"))]
    IntproxySidecar(#[from] IntproxySidecarError),

    #[error("Failed to start mirrord internal proxy sidecar container")]
    #[diagnostic(help("{CONTAINER_HOST_PROXY_HELP}"))]
    IntproxySidecarHostProxyConnection(#[source] IntproxySidecarError),

    #[error("Failed to start mirrord internal proxy sidecar container")]
    #[diagnostic(help("{CONTAINER_TLS_PEM_ACCESS_HELP}"))]
    IntproxySidecarTlsPemAccess(#[source] IntproxySidecarError),

    #[error("Failed to execute command [{command}]: {error}")]
    CommandExec {
        #[source]
        error: io::Error,
        command: CommandDisplay,
    },

    #[error("Unsupported platform used: {0}")]
    UnsupportedPlatform(String),

    #[error("`experimental.seccomp_layer` can't be used with `--entrypoint`")]
    #[diagnostic(help(
        "Under the seccomp layer, mirrord runs the command after the image as the container's whole command, with an entrypoint of its own. Put the program and its arguments after the image instead."
    ))]
    SeccompLayerEntrypoint,

    #[error(
        "`experimental.seccomp_layer` can't be used with `container.platform`, or with `--platform` or Podman's `--arch`, `--os` or `--variant` in the container's options or in `container.cli_extra_args`"
    )]
    #[diagnostic(help(
        "Under the seccomp layer, the container's entrypoint is a static binary from the sidecar's image, built for the CPU of the machine that runs the containers. The program must run on the same CPU, so leave out `container.platform` and the options that select a platform, and use an image for that CPU."
    ))]
    SeccompLayerPlatform,

    #[error("`experimental.seccomp_layer` needs the program's command after the image")]
    #[diagnostic(help(
        "Under the seccomp layer, mirrord runs the command after the image as the container's whole command, with an entrypoint of its own, so the image's own command doesn't run. Put the program and its arguments after the image."
    ))]
    SeccompLayerCommand,
}

/// Errors that can occur when executing the `mirrord extproxy` command.
#[derive(Debug, Error, Diagnostic)]
pub(crate) enum ExternalProxyError {
    #[error("Missing connect info environment variable")]
    #[diagnostic(help("{GENERAL_BUG}"))]
    MissingConnectInfo,

    #[error("Failed to deserialize connect info: {1}")]
    #[diagnostic(help("{GENERAL_BUG}"))]
    DeseralizeConnectInfo(String, serde_json::Error),

    #[error("Main internal proxy logic failed: {0}")]
    #[diagnostic(help("{GENERAL_HELP}"))]
    Intproxy(#[from] ProxyStartupError),

    #[error("Failed to set up TCP listener for accepting intproxy connections: {0}")]
    #[diagnostic(help(
        "If you're trying to run `mirrord container` in WSL, try setting \
        `container.override_host_ip` to the internal container runtime address. \
        {GENERAL_BUG}"
    ))]
    ListenerSetup(std::io::Error),

    #[error("Failed to open log file at `{0}`: {1}")]
    #[diagnostic(help("{GENERAL_HELP}"))]
    OpenLogFile(String, std::io::Error),

    #[cfg(not(target_os = "windows"))]
    #[error("Failed to set sid: {0}")]
    #[diagnostic(help("{GENERAL_HELP}"))]
    SetSid(nix::Error),

    #[error("Failed to prepare mirrord-extproxy TLS acceptor: {0}")]
    #[diagnostic(help("{GENERAL_BUG}"))]
    Tls(#[from] SecureChannelError),

    #[error("External proxy ping pong with the agent failed: {0}")]
    #[diagnostic(help("{GENERAL_BUG}"))]
    PingPongFailed(String),
}

/// Errors that can occur when executing the `mirrord intproxy` command.
#[derive(Debug, Error, Diagnostic)]
pub(crate) enum InternalProxyError {
    #[error("Failed to set up TCP listener for accepting layer connections: {0}")]
    #[diagnostic(help("{GENERAL_BUG}"))]
    ListenerSetup(std::io::Error),

    #[cfg(unix)]
    #[error("Failed to register CI intproxy SIGTERM handler: {0}")]
    #[diagnostic(help("{GENERAL_BUG}"))]
    SignalHandler(std::io::Error),

    #[cfg(not(target_os = "windows"))]
    #[error("Failed to set sid: {0}")]
    #[diagnostic(help("{GENERAL_HELP}"))]
    SetSid(nix::Error),

    #[error("Unable to connect to agent: {0}")]
    #[diagnostic(help("{GENERAL_HELP}"))]
    AgentConnection(#[from] AgentConnectionError),

    #[error("Main internal proxy logic failed: {0}")]
    #[diagnostic(help("{GENERAL_HELP}"))]
    Intproxy(#[from] ProxyStartupError),

    #[error("Failed to infer mirrord config: {0}")]
    #[diagnostic(help("{GENERAL_HELP}"))]
    Config(#[from] ConfigError),

    #[error("Failed to open log file at `{0}`: {1}")]
    #[diagnostic(help("{GENERAL_HELP}"))]
    OpenLogFile(String, std::io::Error),

    #[error("Missing connect info environment variable")]
    MissingConnectInfo,

    #[error("Failed to deserialize connect info `{0}`: {1}")]
    #[diagnostic(help("{GENERAL_BUG}"))]
    DeseralizeConnectInfo(String, serde_json::Error),

    #[error("Initial ping pong with the agent failed: {0}")]
    #[diagnostic(help("{GENERAL_BUG}"))]
    InitialPingPongFailed(String),
}

/// Errors that can occur when executing the `mirrord operator setup` command.
#[derive(Debug, Error, Diagnostic)]
pub(crate) enum OperatorSetupError {
    #[error("mirrord operator setup was deleted")]
    #[diagnostic(help(
        "Please use `mirrord operator install`, or the helm chart https://github.com/metalbear-co/charts/"
    ))]
    Deleted,
}

/// Why a session started with `share` can't run. Each message is written for the user, so it is
/// shown as it is.
#[derive(Debug, Error, Diagnostic)]
pub(crate) enum LocalShareError {
    /// The config has a setting that a shared session can't use.
    #[error(transparent)]
    Config(ConfigError),

    #[error(
        "Share links need a Kubernetes target, and a serverless sessions-manager target can't be shared."
    )]
    UnsupportedSessionsManagerTarget,

    #[error("Share links work only with `mirrord exec`, not with `mirrord container`.")]
    UnsupportedContainer,

    #[error(
        "`mirrord port-forward` can't create a share link, because no local application listens in it. Use `mirrord exec --share`."
    )]
    UnsupportedPortForward,

    /// `mirrord dump`, `mirrord vpn` and `mirrord diagnose` connect to the target with the config
    /// file, but run no local application whose port the link could share.
    #[error(
        "`mirrord {0}` can't create a share link, because it runs no local application. Use `mirrord exec --share`."
    )]
    UnsupportedCommand(&'static str),

    #[error(
        "The internal proxy of the shared session stopped ({0}), so the share link no longer reaches your application."
    )]
    ProxyExit(ExitStatus),

    /// The CLI couldn't read the link from the session's `sessions` view, for example because
    /// the user's roles don't allow `get` on `sessions`. Its text is written for the user.
    #[error(transparent)]
    ReadLink(mirrord_operator::client::SessionShareReadError),

    /// The operator, or the target that the client resolved through it, can't serve a shared
    /// session.
    #[error("{0}")]
    Operator(String),
}

#[derive(Debug, Error, Diagnostic)]
pub(crate) enum CliError {
    #[error(transparent)]
    #[diagnostic(transparent)]
    LocalShare(#[from] LocalShareError),
    /// Do not construct this variant directly, use [`CliError::friendlier_error_or_else`] to allow
    /// for more granular error detection.
    #[error("Failed to create Kubernetes API client: {0}")]
    #[diagnostic(help(
        "Please check that Kubernetes is configured correctly and test your connection with `kubectl get pods`.{GENERAL_HELP}"
    ))]
    CreateKubeApiFailed(KubeApiError),

    #[error("Failed to list mirrord targets: {0}")]
    #[diagnostic(help(
        "Please check that Kubernetes is configured correctly and test your connection with `kubectl get pods`.{GENERAL_HELP}"
    ))]
    ListTargetsFailed(KubeApiError),

    /// Do not construct this variant directly, use [`CliError::friendlier_error_or_else`] to allow
    /// for more granular error detection.
    #[error("Failed to create mirrord-agent: {0}")]
    #[diagnostic(help(
        r"1. Please check the status of the agent pod, using `kubectl get pods` in the relevant namespace.
        2. If you don't see any `mirrord-agent-[...]` pods, then try running `kubectl get jobs`, and `kubectl describe mirrord-agent-[...]`.
        Make sure it is able to fetch the agent image, it didn't fail due to lack of resources, etc.{GENERAL_HELP}"
    ))]
    CreateAgentFailed(KubeApiError),

    /// Friendlier version of the invalid certificate error that comes from a
    /// [`kube::Error::Service`].
    #[error("Kube API operation failed due to missing or invalid certificate: {0}")]
    #[diagnostic(help(
        "Consider enabling `accept_invalid_certificates` in your \
        `mirrord.json`, or running `mirrord exec` with the `-c` flag."
    ))]
    InvalidCertificate(KubeApiError),

    #[error("Failed to communicate with the agent: {0}")]
    #[diagnostic(help("Please check agent status and logs.{GENERAL_HELP}"))]
    InitialAgentCommFailed(String),

    #[cfg(not(target_os = "windows"))]
    #[error("Failed to execute binary `{0}` with args {1:?}")]
    #[diagnostic(help(
        "Please open an issue on our GitHub repository with binary information:
    1. How it was compiled/built.
    2. `file` output on it.
    3. Operating system.
    4. Any extra information you might have.
    5. If you can provide way to build the binary, that would be great.{GENERAL_HELP}"
    ))]
    BinaryExecuteFailed(String, Vec<String>),

    /// The CLI couldn't execute its own binary, at the path in the variant, as the seccomp layer's
    /// wrapper.
    #[cfg(not(target_os = "windows"))]
    #[error(
        "Failed to execute mirrord's own binary `{}` to run the program under the seccomp layer",
        .0.display()
    )]
    #[diagnostic(help(
        "Under `experimental.seccomp_layer`, `mirrord exec` executes its own binary again as the layer's wrapper, which then runs the program. Check that the binary still exists at this path, for example that an update didn't replace it while mirrord was running.{GENERAL_HELP}"
    ))]
    WrapperExecuteFailed(PathBuf, #[source] nix::errno::Errno),

    #[cfg(windows)]
    #[error("Failed to execute binary `{0}`")]
    #[diagnostic(help(
        "Please open an issue on our GitHub repository with binary information:
    1. How it was compiled/built.
    2. Operating system and version.
    3. Any extra information you might have.
    4. If you can provide way to build the binary, that would be great.{GENERAL_HELP}"
    ))]
    WindowsBinaryExecuteFailed(String, #[source] Box<mirrord_layer_lib::error::LayerError>),

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[error("Binary is SIP protected and rosetta is missing")]
    #[diagnostic(help(
        r#"
    The file you are trying to run, `{0}`, is either SIP protected or a script with a
    shebang that leads to a SIP protected binary. In order to bypass SIP protection,
    mirrord creates a non-SIP version of the binary and runs that one instead of the
    protected one. The non-SIP version is however an x86_64 file, so in order to run
    it on apple hardware, rosetta has to be installed.
    Rosetta can be installed by runnning:

    softwareupdate --install-rosetta
    {GENERAL_HELP}
    "#
    ))]
    RosettaMissing(String),

    #[error("Failed to verify mirrord config: {0}")]
    #[diagnostic(help(r#"Inspect your config file and arguments provided.{GENERAL_HELP}"#))]
    ConfigError(mirrord_config::config::ConfigError),

    /// A `target.tag_filter` or `target.jq_filter` that the config's own verification refuses,
    /// or the `operator` setting that the filters require.
    /// Kept apart from [`CliError::ConfigError`] because only the user's config is at fault, so
    /// the refusal is no bug to report, as when the operator refuses a filter
    /// ([`CliError::TaskSelectorRefused`]). The message is written for the user and shown as it
    /// is.
    #[error("Failed to verify mirrord config: {message}")]
    #[diagnostic(help("Correct `{setting}` in the mirrord config."))]
    TaskSelectorConfig {
        setting: Cow<'static, str>,
        message: String,
    },

    #[cfg(unix)]
    #[error("Failed to set up the local directory for prefetched files: {0}")]
    #[diagnostic(help(
        "The files listed in `feature.fs.prefetch` are copied into a new directory under your \
        temporary directory (`$TMPDIR`, or `/tmp` when unset). Please check that it exists, is \
        writable, and has free space.{GENERAL_HELP}"
    ))]
    Prefetch(#[from] crate::prefetch::PrefetchError),

    #[error("Failed to run command `{command}` due to missing argument `{arg}`")]
    MissingArg { command: String, arg: String },

    #[error("Failed to access env file at `{0}`: {1}")]
    #[diagnostic(help(
        "Please check that the path is correct and that you have permissions to read it.{GENERAL_HELP}"
    ))]
    EnvFileAccessError(PathBuf, dotenvy::Error),

    #[cfg(target_os = "macos")]
    #[error("SIP Error: `{0:#?}`")]
    #[diagnostic(help(
        r#"This issue is related to SIP on macOS. Please create an issue or consult with us on Slack
        {GENERAL_HELP}"#
    ))]
    SipError(#[from] mirrord_sip::SipError),

    #[cfg(target_os = "macos")]
    #[error("Failed to send the Rosetta fallback report: {0}")]
    RosettaReportRequest(#[from] reqwest::Error),

    #[error(transparent)]
    #[diagnostic(transparent)]
    OperatorSetupError(#[from] OperatorSetupError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    OperatorInstall(#[from] OperatorInstallError),

    #[error("`mirrord operator status` command failed! Could not retrieve operator status API.")]
    #[diagnostic(help("{GENERAL_HELP}"))]
    OperatorStatusNotFound,

    #[error("Failed to extract mirrord-layer to `{0}`: {1}")]
    #[diagnostic(help("{GENERAL_BUG}"))]
    LayerExtractError(PathBuf, std::io::Error),

    #[error("Failed to serialize JSON: {0}")]
    #[diagnostic(help("{GENERAL_BUG}"))]
    JsonSerializeError(#[from] serde_json::Error),

    #[error("Failed to connect to mirrord-console: {0}")]
    #[diagnostic(help("Check that mirrord-console is running.{GENERAL_HELP}"))]
    ConsoleConnectError(#[from] ConsoleError),

    #[error("An error ocurred when spawning internal proxy: {0}")]
    #[diagnostic(help("{GENERAL_BUG}"))]
    InternalProxySpawnError(String),

    /// Errors produced by `mirrord container` command.
    #[error(transparent)]
    #[diagnostic(transparent)]
    ContainerError(#[from] ContainerError),

    /// Errors produced by `mirrord extproxy` command.
    #[error(transparent)]
    #[diagnostic(transparent)]
    ExternalProxyError(#[from] ExternalProxyError),

    /// Errors produced by `mirrord intproxy` command.
    #[error(transparent)]
    #[diagnostic(transparent)]
    InternalProxyError(#[from] InternalProxyError),

    /// Errors produced by the internal `mirrord crash-monitor` command.
    #[cfg(windows)]
    #[error("An error occurred in the crash monitor: {0}")]
    #[diagnostic(help("{GENERAL_BUG}"))]
    CrashMonitorError(String),

    /// Errors produced by `mirrord vpn` command.
    #[error(transparent)]
    #[diagnostic(help("{GENERAL_HELP}"))]
    VpnError(#[from] VpnError),

    #[error("Getting cli path failed {0:#?}")]
    #[diagnostic(help("{GENERAL_BUG}"))]
    CliPathError(std::io::Error),

    #[error("Failed to wait until internal proxy exits: {0}")]
    #[diagnostic(help("{GENERAL_BUG}"))]
    InternalProxyWaitError(std::io::Error),

    #[error("Failed to build async runtime: {0}")]
    #[diagnostic(help("{GENERAL_BUG}"))]
    RuntimeError(std::io::Error),

    /// Errors produced by `mirrord config`.
    #[error(transparent)]
    #[diagnostic(transparent)]
    GlobalConfig(#[from] GlobalConfigError),

    #[error("Feature `{0}` requires using mirrord operator")]
    #[diagnostic(help(
        "The mirrord operator is part of mirrord for Teams. \
        You can get started with mirrord for Teams at this link: https://app.metalbear.com/?utm_source=requiresoperator&utm_medium=cli\n\
        {AGENT_OPERATOR_HINT}"
    ))]
    FeatureRequiresOperatorError(String),

    #[error("Feature `{feature}` is not supported in mirrord operator {operator_version}.")]
    #[diagnostic(help(
        "Upgrade the mirrord operator to a version that supports it, or remove the setting \
         that needs it from your mirrord config.{GENERAL_HELP}"
    ))]
    FeatureNotSupportedInOperatorError {
        feature: String,
        operator_version: String,
    },

    #[error("Feature `{feature}` is not enabled on the mirrord operator.")]
    #[diagnostic(help(
        "This feature is supported by the operator's version but turned off in its Helm values. \
        Ask your cluster administrator to enable it{enable_hint}.{GENERAL_HELP}"
    ))]
    FeatureDisabledInOperatorError {
        feature: String,
        /// How to switch the feature on, e.g. ", e.g. `helm upgrade ... --set
        /// operator.previewEnv=true`", or empty when no single Helm value turns it on.
        enable_hint: String,
    },

    #[error(
        "The mirrord operator is a management-only multi-cluster Primary and cannot run a \
         single-cluster session on itself ({cause})."
    )]
    #[diagnostic(help(
        "A management-only Primary links the workload clusters but runs no workloads, so a session \
         forced onto it has nothing to target. Remove `multi_cluster: false` from your mirrord \
         config, and unset `MIRRORD_MULTI_CLUSTER` (or set it to `true`) since the environment \
         variable overrides the file, so the session spans the workload clusters; label targets \
         are not yet supported \
         in multi-cluster sessions, so name the target instead. If the Primary does run \
         workloads, ask your cluster administrator to set \
         `operator.multiCluster.managementOnly=false` in the operator Helm values.{GENERAL_HELP}"
    ))]
    ManagementOnlyPrimarySingleClusterSession { cause: &'static str },

    #[error("mirrord operator does not serve the operator-hosted sessions-manager.")]
    #[diagnostic(help(
        "Serverless targets with `operator: true` connect through the sessions-manager hosted by \
        the mirrord operator. Ask your cluster administrator to enable it with \
        `operator.sessionsManager=true` in the operator Helm chart, or set `operator: false` to \
        use a standalone sessions-manager.{GENERAL_HELP}"
    ))]
    ServerlessSessionsManagerNotServed,

    #[error("failed to read which MetalBear cloud the sessions-manager trusts")]
    #[diagnostic(help(
        "Check `MIRRORD_METALBEAR_CLOUD_URL`, or unset it to use https://app.metalbear.com.\
        {GENERAL_HELP}"
    ))]
    SessionsManagerCloudUrl(#[source] mirrord_sessions_manager_client::SessionsManagerClientError),

    #[error("the sessions-manager URL is invalid")]
    #[diagnostic(help(
        "Check `sessions_manager.url` in the mirrord config and `MIRRORD_SESSIONS_MANAGER_URL`, \
        which overrides it, or unset both to use the MetalBear Cloud sessions-manager.\
        {GENERAL_HELP}"
    ))]
    SessionsManagerUrl(#[source] mirrord_sessions_manager_client::SessionsManagerClientError),

    #[error("failed to connect to the serverless target's agent through sessions-manager: {0}")]
    #[diagnostic(help("{GENERAL_HELP}"))]
    SessionsManagerConnect(mirrord_sessions_manager_client::SessionsManagerClientError),

    /// Kept apart from [`CliError::SessionsManagerConnect`] because the operator refuses only
    /// what the user configured, so the refusal is no bug to report.
    #[error("the operator refused the target's task filters: {0}")]
    #[diagnostic(help(
        "Correct the filter it names in `target.tag_filter` or `target.jq_filter` in the mirrord \
        config."
    ))]
    TaskSelectorRefused(String),

    /// Kept apart from [`CliError::SessionsManagerConnect`] because the timeout's message alone
    /// doesn't say what to fix, while the other errors name it themselves.
    #[error("timed out connecting to the serverless target's agent through sessions-manager")]
    #[diagnostic(help(
        "Either sessions-manager didn't answer, or no workload of the target registered with it. \
        Check that the target's workload runs the mirrord remote bootstrap, and that it reaches \
        the same sessions-manager as this session. Its logs show whether it registered.\
        {GENERAL_HELP}"
    ))]
    SessionsManagerConnectTimeout,

    #[error("mirrord operator {0} failed: {1}")]
    #[diagnostic(help("{GENERAL_HELP}"))]
    OperatorBranchCreationFailed(OperatorOperation, String),

    #[error(
        "branch `{branch_id}` was created with copy mode \"{existing_mode}\", this session asks \
         for \"{requested_mode}\""
    )]
    #[diagnostic(help(
        "It was created by {created_by}. Every session under one key shares the branch: ask for \
         the copy mode it was created with, start under a different key, or, if nothing uses it \
         anymore, remove it with `mirrord db-branches destroy` (`mirrord db-branches status` \
         lists the names)."
    ))]
    BranchCopyModeMismatch {
        branch_id: String,
        existing_mode: String,
        requested_mode: String,
        created_by: String,
    },

    #[error(
        "the db_branches resolved from the target's MirrordSplitConfig do not fit this config: {0}"
    )]
    #[diagnostic(help(
        "Fix the `dbBranches` entry on the MirrordSplitConfig, or the part of this config it \
         conflicts with, such as `feature.env.override`."
    ))]
    ResolvedDbBranchesInvalid(#[source] ConfigError),

    #[error("{0}")]
    #[diagnostic(help(
        "The operator resolves `feature.db_branches: \"*\"` or a list of ids against the \
         `dbBranches` on the target's MirrordSplitConfig. Check the ids the workload has, or \
         define the branches inline in `feature.db_branches`."
    ))]
    SplitConfigDbBranches(String),

    #[error("{0}")]
    #[diagnostic(help(
        "`migrations` (`feature.db_branches.migrations` in the mirrord config, or \
         `services.<name>.migrations` in `mirrord-up.yaml`) replaces the migrations of the \
         workload's SQL `dbBranches` entries on its MirrordSplitConfig. Fix it as the message \
         above says, or remove it to keep each entry's own migrations."
    ))]
    SplitConfigMigrations(String),

    #[error("{0}")]
    #[diagnostic(help(
        "Request one of the entry's allowed modes in `feature.db_branches.copy.mode`, or drop \
         `copy` to use each entry's own mode. Or ask the MirrordSplitConfig owner to add the mode \
         to the entry's `copy.allowedModes`."
    ))]
    SplitConfigCopyModeNotAllowed(String),

    #[error("mirrord operator API failed: {0} failed with {1}")]
    #[diagnostic(help(
    "Please check the following:
    1. The operator is running and the logs are not showing any errors.
    2. You have sufficient permissions to use the operator (mirrord-operator-user role bound to you)

    If you want to run without the operator, please set `\"operator\": false` in the mirrord configuration file.

    Please remember that some features are supported only when using mirrord operator (https://metalbear.com/mirrord/docs/overview/teams?utm_source=erropfailed&utm_medium=cli#supported-features).{GENERAL_HELP}"))]
    OperatorApiFailed(OperatorOperation, kube::Error),

    #[error("mirrord operator rejected {0}: {1}")]
    #[diagnostic(help(
        "If the problem refers to mirrord operator license, visit https://app.metalbear.com to manage or renew your license.{GENERAL_HELP}"
    ))]
    OperatorApiForbidden(OperatorOperation, String),

    /// A license refusal that the CLI finds in the operator's license gates and advertised
    /// features before it sends the request. Unlike [`Self::PaidFeatureRequiresPlan`], which the
    /// operator returns without the feature, the CLI knows which feature was refused, so `summary`
    /// names it next to its config key: several features share a key such as `target.path`.
    /// `summary` is built in `From<OperatorApiError>` because its wording depends on the required
    /// plan.
    #[error("{summary}")]
    #[diagnostic(help(
        "Ask your cluster administrator to upgrade the operator's mirrord plan at https://app.metalbear.com/billing?utm_source=licensegate&utm_medium=cli&utm_content={}",
        gate.feature_config_key
    ))]
    LocalPaidFeatureRequiresPlan {
        feature: NewOperatorFeature,
        gate: PaidFeatureGate,
        summary: String,
    },

    #[error("{gate}")]
    #[diagnostic(help(
        "Ask your cluster administrator to add a license at https://app.metalbear.com/billing?utm_source=licensegate&utm_medium=cli&utm_content={}",
        gate.feature_config_key
    ))]
    PaidFeatureRequiresPlan { gate: PaidFeatureGate },

    #[error(
        "mirrord operator license expired. Visit https://app.metalbear.com to renew your license"
    )]
    #[diagnostic(help("{GENERAL_HELP}"))]
    OperatorLicenseExpired,

    #[error("Failed to build a websocket connect request: {0:#?}")]
    #[diagnostic(help("{GENERAL_BUG}"))]
    ConnectRequestBuildError(HttpError),

    #[error("Configured baggage is not a valid HTTP header value: {0}")]
    InvalidBaggageHeader(http::header::InvalidHeaderValue),

    #[error("Ping pong with the agent failed: {0}")]
    #[diagnostic(help(
        "This usually means that connectivity was lost while pinging.{GENERAL_HELP}"
    ))]
    PingPongFailed(String),

    #[error("Failed to prepare mirrord operator client certificate: {0}")]
    #[diagnostic(help("{GENERAL_BUG}"))]
    OperatorClientCertError(String),

    /// The operator rejected the client certificate request (RBAC).
    #[error("mirrord operator rejected the client certificate request: {0}")]
    #[diagnostic(help(
        "Your Kubernetes user or service account might be missing `create` \
    permission on the `mirrordclusteroperatorusercredentials.operator.metalbear.co` \
    resource at cluster scope, normally granted by binding the `mirrord-operator-user` \
    ClusterRole installed with the operator.
    You can check this with:
    `kubectl auth can-i create mirrordclusteroperatorusercredentials.operator.metalbear.co`

    If you don't have this permission, ask your cluster administrator to grant it.{GENERAL_HELP}"
    ))]
    OperatorClientCertForbidden(String),

    /// The client certificate resource is missing even though the operator itself was found -
    /// the running operator advertises a feature that its current version/rollout doesn't
    /// actually serve, e.g. an in-progress or incomplete upgrade.
    #[error("mirrord operator's client certificate resource is not available in the cluster: {0}")]
    #[diagnostic(help(
        "The mirrord operator was found, but the resource it uses to issue client certificates \
    is not being served.

    Please upgrade the mirrord operator to the latest version and make sure the rollout has \
    finished, then try again.{GENERAL_HELP}"
    ))]
    OperatorClientCertResourceNotFound(String),

    #[error("mirrord operator was not found in the cluster.")]
    #[diagnostic(help(
        "Either this command requires the mirrord operator, or `\"operator\": true` is set in your configuration.\n\
        If the operator is installed, check your Kubernetes RBAC permissions.\n\
        Ask your cluster administrator to bind the `mirrord-operator-user` ClusterRole to your Kubernetes user if the binding is missing.\n\
        After a successful operator session, mirrord remembers `\"operator\": true` in the global configuration at `~/.mirrord/mirrord.json`. \
        If the operator is no longer installed, run `mirrord config set operator false` to turn it off or set `\"operator\": false` in your configuration file.\n\
        Read more here: https://metalbear.com/mirrord/docs/overview/quick-start/#operator.\n{AGENT_OPERATOR_HINT}{GENERAL_HELP}"
    ))]
    OperatorNotInstalled,

    /// The operator login `mirrord login --url` selected cannot be used for this run: the config
    /// turns the operator off, or the store could not be read. The message names the command to
    /// run. An expired login is [`Self::OperatorLoginExpired`].
    #[error(transparent)]
    #[diagnostic(help(
        "`mirrord whoami` shows the operator login in use. Log out of it with `mirrord logout --url <url>` to go back to your kubeconfig."
    ))]
    OperatorAccess(OperatorAccessError),

    /// The operator login in use expired. The IDE extensions read the code from the JSON error
    /// and offer a Log in action for the login `mirrord whoami -o json` names as active, so the
    /// code stays the same when the message is reworded.
    #[error(transparent)]
    #[diagnostic(
        code(mirrord::login_expired),
        help(
            "`mirrord whoami` shows the operator login in use. Log out of it with `mirrord logout --url <url>` to go back to your kubeconfig."
        )
    )]
    OperatorLoginExpired(LoginExpired),

    #[error("mirrord returned a target resource of unknown type: {0}")]
    #[diagnostic(help("{GENERAL_BUG}"))]
    OperatorReturnedUnknownTargetType(String),

    #[error(
        "Failed to make secondary agent connection: Agent port-forward WebSocket upgrade failed: {0}"
    )]
    #[diagnostic(help(
        "Please check that Kubernetes is configured correctly and test your connection with `kubectl get pods`.{GENERAL_HELP}"
    ))]
    PortForwardingSetupError(KubeApiError),

    #[error("Failed to make secondary agent connection (TLS): {0}")]
    AgentConnTlsError(#[from] ConnectionTlsError),

    #[error("An error occurred in the port-forwarding process: {0}")]
    PortForwardingError(#[from] PortForwardError),

    #[error("An error occurred in the wizard while fetching target data: {0}")]
    WizardTargetError(#[from] KubeApiError),

    #[error("Failed to execute authentication command specified in kubeconfig: {0}")]
    #[diagnostic(help("
        mirrord failed to execute Kube authentication command.
        This can happen when the command is not specified using absolute path and cannot be found in $PATH in the context where mirrord is invoked.
        Possible fixes:
        1. Run `mirrord fix kubeconfig` from a terminal.
        2. Change global $PATH to include the authentication command and relaunch the IDE/terminal.
        3. In the kubeconfig, specify the command with an absolute path.{GENERAL_HELP}
    "))]
    KubeAuthExecFailed(io::Error),

    #[error("Failed resolving target while using the mirrord-operator: {0}")]
    #[diagnostic(help(
        "
        mirrord failed to resolve or validate a target.
        Target resolution failure happens when the target cannot be found, or doesn't exist.
        - Validation may fail for a variety of reasons, such as: target is in an invalid state, or missing required fields.
        - When using label targeting, check that all configured label keys and values are valid Kubernetes labels.
        - Please check that your Kubernetes user has access to the target, and that the target actually exists in the cluster.
    "
    ))]
    OperatorTargetResolution(KubeApiError),

    #[error("Unsupported target configuration: {0}")]
    #[diagnostic(help("{GENERAL_HELP}"))]
    UnsupportedTargetConfig(String),

    /// A `mirrord preview` feature that reads the cluster's own resources ran while logged in to
    /// an operator through SSO, whose URL serves only the operator's API.
    #[error(
        "{feature} can't be used while logged in to {url}, which serves only the operator's API. \
         Run mirrord logout --url {url} first."
    )]
    #[diagnostic(help(
        "After the logout, mirrord uses your kubeconfig. `mirrord whoami` shows the operator \
         logins in use."
    ))]
    PreviewNeedsKubeconfig {
        /// What the run asked for, as the user wrote it.
        feature: &'static str,
        /// The URL of the operator login in use.
        url: String,
    },

    #[error("A null byte was found when trying to execute process: {0}")]
    ExecNulError(#[from] NulError),

    #[error("Couldn't resolve binary name '{0}': {1}")]
    BinaryWhichError(String, String),

    #[error(transparent)]
    ParseInt(ParseIntError),

    #[error(transparent)]
    ProfileError(#[from] ProfileError),

    #[cfg(not(target_os = "windows"))]
    #[error(
        "Failed to execute the binary: execve failed with {}",
        nix::errno::Errno::E2BIG
    )]
    #[diagnostic(help(
        "This can happen when the environment of the target is too large to load locally through execve arguments.
        Please use `feature.env.load_from_process`."
    ))]
    ExecveE2Big,

    #[cfg(target_os = "linux")]
    #[error(transparent)]
    #[diagnostic(transparent)]
    SeccompLayer(#[from] crate::layer_linux::SeccompLayerError),

    #[cfg(not(target_os = "windows"))]
    #[error(
        "`{binary}` never loads the mirrord layer ({reason}), so mirrord can't hold it for a debugger"
    )]
    #[diagnostic(help(
        "On Linux and macOS the mirrord layer holds the program for the debugger, from inside the program. Debug a build of the program that loads it: dynamically linked, not setuid or setgid, and on macOS not excluded by `skip_sip`.{GENERAL_HELP}"
    ))]
    DebugHoldWithoutLayer { binary: String, reason: NoLayer },

    #[cfg(not(target_os = "windows"))]
    #[error(
        "`mirrord ci start` runs `{0}` as a child here (in the background, or with its output in files), so mirrord can't hold it for a debugger"
    )]
    #[diagnostic(help(
        "On Linux and macOS the hold is bound to the process `mirrord exec` turns into, and this run starts a separate one. Unset `ci.output_dir` in the mirrord config (or `MIRRORD_CI_API_KEY`) to debug it.{GENERAL_HELP}"
    ))]
    DebugHoldSpawnedByCi(String),

    #[error("mirrord dump session failed: {0}")]
    DumpError(#[from] DumpSessionError),

    #[error("Failed to copy the session target: {}", message.as_deref().unwrap_or("unknown reason"))]
    OperatorCopyTargetFailed { message: Option<String> },

    #[error("operator operation timed out: {}", operation)]
    #[diagnostic(help(
        "mirrord gave up waiting for the operator to finish this operation. For database \
        branches this usually means the branch pod never became ready: check its state with \
        `kubectl get pods` in the target namespace (`kubectl describe` shows why it is stuck, \
        e.g. an invalid `image` or `version` in `feature.db_branches`), or increase \
        `creation_timeout_secs` if creation is just slow.{GENERAL_HELP}"
    ))]
    OperatorOperationTimeout { operation: String },

    #[error("Failed to setup mirrord startup retry config with `{0}`")]
    #[diagnostic(help(
        "This may happen when `startup_retry.min_ms > startup_retry.max_ms` or when `startup_retry.max_ms == 0`. If this is not the case in your config, then this might be a bug!"
    ))]
    InvalidBackoff(String),

    #[error("Job Agent's Pod got deleted during initialization")]
    #[diagnostic(help(
        "This likely means that you don't have the required permissions to spawn it.
        Look into your namespace's Pod Security admission controllers and try mirrord for Teams if the issue persists.
        You can get started with mirrord for Teams at this link: https://app.metalbear.com/?utm_source=noperm&utm_medium=cli"
    ))]
    AgentPodDeleted,

    #[error(
        "The target node `{node_name}` has no capacity for a new agent pod (currently running {pod_count} pods)"
    )]
    #[diagnostic(help(
        "The Kubernetes node where the target pod runs has reached its pod limit. You can either:
        1. Free up pod capacity on the node by deleting unused pods.
        2. Use ephemeral containers instead, which do not count toward the node's pod limit.
           Set `\"agent\": {{ \"ephemeral\": true }}` in your mirrord config file,
           or set the environment variable MIRRORD_EPHEMERAL_CONTAINER=true.{GENERAL_HELP}"
    ))]
    NodeOutOfPods { node_name: String, pod_count: usize },

    #[error("Detected mirrord being run within mirrord")]
    #[diagnostic(help(
        "Running mirrord within mirrord is likely to fail or introduce severe slowness. \
        If you are using a mirrord IDE plugin, please check that your build/run script \
        does not invoke mirrord."
    ))]
    NestedExec,

    #[error(transparent)]
    #[diagnostic(transparent)]
    MirrordForCi(#[from] CiError),

    #[error("The '{0}' command is not currently supported on Windows")]
    UnsupportedOnWindows(String),

    #[cfg(windows)]
    #[error("Failed to open process {0} for attachment")]
    AttachProcessOpenFailed(u32, #[source] stork::Error),

    #[cfg(windows)]
    #[error("Failed to inject layer into process {0}")]
    AttachStorkFailed(u32, #[source] stork::Error),

    #[cfg(windows)]
    #[error("Failed to inject layer into process {0}: {1}")]
    AttachInjectionFailed(u32, String),

    #[cfg(windows)]
    #[error(
        "Timed out waiting for layer to signal injection complete in process {0} (30s timeout)"
    )]
    AttachLayerTimeout(u32),

    #[cfg(windows)]
    #[error("`mirrord pitm` requires the `MIRRORD_CHILD_ENV` environment variable to be set")]
    #[diagnostic(help(
        "`pitm` is intended to be invoked by the IntelliJ plugin, which base64-encodes the JSON \
         payload of env vars from `mirrord ext` into `MIRRORD_CHILD_ENV`."
    ))]
    PitmMissingChildEnv,

    #[cfg(windows)]
    #[error("Failed to decode `MIRRORD_CHILD_ENV`: {0}")]
    PitmInvalidChildEnv(String),

    #[cfg(windows)]
    #[error("Invalid `MIRRORD_INJECTION_METHOD` for the `mirrord pitm` child: {0}")]
    #[diagnostic(help(
        "Set `MIRRORD_INJECTION_METHOD` to `load-library`, `apc` or `iat`, or unset it to use \
         `load-library`."
    ))]
    PitmInvalidInjectionMethod(
        mirrord_layer_lib::process::windows::injection::InjectionMethodError,
    ),

    #[cfg(windows)]
    #[error("`mirrord pitm` was invoked without a target executable")]
    PitmMissingExe,

    #[cfg(windows)]
    #[error("`mirrord pitm` failed to launch target process `{0}`: {1}")]
    PitmExecuteFailed(String, String),

    #[error(transparent)]
    ApiKey(#[from] ApiKeyError),

    #[error("Local Redis error: {0}")]
    #[diagnostic(help("Install redis-server with"))]
    LocalRedisError(String),

    #[error("error while fixing kubeconfig")]
    FixKubeconfig(#[from] FixKubeconfigError),

    #[error("No image specified for preview environment")]
    #[diagnostic(help(
        "Specify the image using `-i <image>` or set `feature.preview.image` in your mirrord config file."
    ))]
    PreviewImageRequired,

    #[error("No target specified for preview environment")]
    #[diagnostic(help(
        "Specify the target using `-t <target>` or set `target.path` in your mirrord config file."
    ))]
    PreviewTargetRequired,

    #[error("No target specified for preview environment")]
    #[diagnostic(help(
        "Specify the target using `-t <target>` or set `target.path` in your mirrord config \
         file. A preview may run without a target only to have the operator provision branch \
         databases: set `feature.db_branches` to do that. A local Redis branch runs on your \
         machine, so it does not count."
    ))]
    PreviewTargetOrDbBranchesRequired,

    #[error("Failed to resolve target for preview environment: {0}")]
    #[diagnostic(help("Please check that the target exists and has running pods.{GENERAL_HELP}"))]
    PreviewTargetResolutionFailed(String),

    #[error("Failed to create preview session resource: {0}")]
    #[diagnostic(help(
        "Please check that the operator is running and that you have sufficient permissions \
        to create PreviewSession resources in the target namespace.{GENERAL_HELP}"
    ))]
    PreviewSessionRejected(String),

    #[error("Failed to create the secret holding preview secret mounts: {0}")]
    #[diagnostic(help(
        "The operator stores your `secret_mounts` file contents in a Kubernetes Secret. \
        Check that the operator is running and healthy, and see its logs for details.{GENERAL_HELP}"
    ))]
    PreviewSecretMountFailed(String),

    #[error("Failed to sync the local code into the preview environment")]
    #[diagnostic(help(
        "The operator relays the sync to a sidecar in the preview pod. Check that the operator \
        is running and healthy, and see its logs and the logs of the pod's `mirrord-sync` \
        container for details.{GENERAL_HELP}"
    ))]
    PreviewSyncFailed(#[source] Box<dyn std::error::Error + Send + Sync>),

    #[error("Failed to read `{}` to sync it into the preview environment", path.display())]
    #[diagnostic(help(
        "Check that you can read the files under the `sync` directory. A file that a tool removes \
        while the CLI reads it fails the read too, and running the command again syncs the \
        files.{GENERAL_HELP}"
    ))]
    PreviewSyncReadFailed {
        path: PathBuf,
        #[source]
        error: io::Error,
    },

    #[error("Failed to watch `{}` for changes", path.display())]
    #[diagnostic(help(
        "The CLI watches each directory under `sync` that it syncs. When the cause says that the \
        system allows too few watches, raise `fs.inotify.max_user_watches`, or leave large \
        directories out with `ignore` or `.gitignore`.{GENERAL_HELP}"
    ))]
    PreviewSyncWatchFailed {
        path: PathBuf,
        #[source]
        error: notify::Error,
    },

    #[error("The `sync.prepare` command failed in the preview pod")]
    #[diagnostic(help(
        "The end of its output is above. Fix `sync.prepare.command`, or the files that it reads, \
        and run `mirrord preview sync` again.{GENERAL_HELP}"
    ))]
    PreviewSyncPrepareFailed,

    #[error("{}", mirrord_operator::sync::UnpairReason::Replaced)]
    #[diagnostic(help(
        "Only one CLI syncs into a preview environment at a time, and a newer CLI takes over \
        from an earlier one. This CLI stopped, and left the preview environment as it is.\
        {GENERAL_HELP}"
    ))]
    PreviewSyncReplaced,

    #[error("The `sync` path `{}` is not a local directory", .0.display())]
    #[diagnostic(help(
        "`sync.files[].local` in `mirrord-up.yaml` is resolved against the directory that contains \
        the file.{GENERAL_HELP}"
    ))]
    PreviewSyncLocalNotADirectory(PathBuf),

    #[error("A preview environment with `sync` can't start idle")]
    #[diagnostic(help(
        "The preview pod waits for the CLI to sync the local code, and an idle preview has no \
        pod to sync into. Remove `feature.preview.idle.start_idle`.{GENERAL_HELP}"
    ))]
    PreviewSyncStartIdle,

    #[error("A preview environment with `sync` needs one replica, not {0}")]
    #[diagnostic(help(
        "Only one pod at a time can write the code volume. Set `feature.preview.replicas` to \
        1.{GENERAL_HELP}"
    ))]
    PreviewSyncReplicas(i32),

    #[error("A preview environment with `sync` can't autoscale")]
    #[diagnostic(help(
        "Only one pod at a time can write the code volume, and an autoscaler would add pods. \
        Remove `feature.preview.autoscale` (mirrord.json) or the service's `preview.autoscale` \
        (mirrord-up.yaml).{GENERAL_HELP}"
    ))]
    PreviewSyncAutoscale,

    #[error("A preview environment with `sync` can't target a CronJob")]
    #[diagnostic(help(
        "A CronJob creates its pods on a schedule, after the CLI has synced. Preview the CronJob \
        with `mirrord preview up` instead.{GENERAL_HELP}"
    ))]
    PreviewSyncCronJobTarget,

    #[error("A preview environment with `sync` can't run on this multicluster operator")]
    #[diagnostic(help(
        "This primary operator doesn't relay the sync to the Default cluster, whose preview pod \
        runs the code, so the preview isn't created. Upgrade the operator of the primary and of \
        the Default cluster to the version that advertises multicluster code sync, or preview the \
        service with `mirrord preview up` instead.{GENERAL_HELP}"
    ))]
    PreviewSyncMultiCluster,

    #[error("A preview environment with `sync` doesn't support a Windows client")]
    #[diagnostic(help(
        "Run `mirrord preview sync` on Linux or macOS, or preview the service with `mirrord \
        preview up` instead.{GENERAL_HELP}"
    ))]
    PreviewSyncOnWindows,

    #[error(
        "The `sync.prepare.triggered_by` glob `{}` doesn't lie under the `local` of a `sync.files` \
         entry",
        .0.display()
    )]
    #[diagnostic(help(
        "The preview pod only has the files that the CLI syncs, so a glob can only match those. \
        The globs are resolved against the directory that contains `mirrord-up.yaml`, as \
        `sync.files[].local` is, and each must start with the `local` of an entry spelled out, with \
        wildcards only below it.{GENERAL_HELP}"
    ))]
    PreviewSyncTriggeredByOutsideLocal(PathBuf),

    #[error("The settings of the service's preview with `sync` are invalid: {0}")]
    #[diagnostic(help("{GENERAL_HELP}"))]
    PreviewSyncConfigInvalid(#[from] PreviewSyncConfigError),

    #[error(
        "Failed to read the TLS client certificate file `{path}` for preview delivery: {error}"
    )]
    #[diagnostic(help(
        "`feature.network.incoming.tls_delivery.client_cert` and `client_key` must be readable PEM \
        files on this machine: the CLI stores their contents in the preview session's Secret so \
        the operator can present them to the preview pod.{GENERAL_HELP}"
    ))]
    PreviewTlsClientAuthFile {
        path: PathBuf,
        #[source]
        error: io::Error,
    },

    #[error("Preview session failed: {message}{}", format_preview_logs(logs))]
    #[diagnostic(help(
        "The operator reported a failure while setting up the preview environment. \
        Check the operator logs for more details.{GENERAL_HELP}"
    ))]
    PreviewSessionFailed {
        message: String,
        /// Output of the preview's pods, when the operator managed to capture any.
        logs: Vec<PreviewPodLogs>,
    },

    #[error("Preview session was unexpectedly deleted while waiting for it to become ready")]
    #[diagnostic(help(
        "Something in your cluster deleted the PreviewSession resource before it became ready. \
        Check for external controllers, admission webhooks, or resource quotas that may \
        be removing custom resources.{GENERAL_HELP}"
    ))]
    PreviewSessionDeleted,

    #[error("Failed to watch preview session status: {0}")]
    #[diagnostic(help("{GENERAL_BUG}"))]
    PreviewWatchFailed(String),

    #[error("Preview environment creation timed out{}", format_preview_logs(logs))]
    #[diagnostic(help(
        "The preview pod did not become ready within the configured timeout. \
        You can increase the timeout with `feature.preview.creation_timeout_secs` in your config file. \
        Check the operator logs for more details.{GENERAL_HELP}"
    ))]
    PreviewTimeout {
        /// Output of the preview's pods as of the moment the CLI gave up.
        logs: Vec<PreviewPodLogs>,
    },

    #[error(
        "Preview environment creation timed out while a `mirrord exec` session paused the \
        preview{}",
        format_preview_logs(logs)
    )]
    #[diagnostic(help(
        "The operator pauses a preview while a `mirrord exec` session targets it, and the preview \
        pod applies no sync until that session ends. Run `mirrord preview sync` again once it has \
        ended."
    ))]
    PreviewSyncPaused {
        /// Output of the preview's pods as of the moment the CLI gave up.
        logs: Vec<PreviewPodLogs>,
    },

    #[error(
        "Preview environment creation timed out while the operator wasn't ready to take the \
        sync: {reason}{}",
        format_preview_logs(logs)
    )]
    #[diagnostic(help(
        "The operator answered that the preview isn't ready for the sync until the CLI gave up. \
        On a multicluster operator, the primary relays the sync once it has copied the preview \
        to the Default cluster, and the Default cluster's operator still had no copy. Check the \
        primary operator's logs for why the copy wasn't created. You can increase the timeout \
        with `feature.preview.creation_timeout_secs` in your config file.{GENERAL_HELP}"
    ))]
    PreviewSyncNotReady {
        /// The operator's last answer, with its causes.
        reason: String,
        /// Output of the preview's pods as of the moment the CLI gave up.
        logs: Vec<PreviewPodLogs>,
    },

    #[error("Failed to list preview sessions: {0}")]
    #[diagnostic(help(
        "Please check that you have permissions to list PreviewSession resources \
        and that the operator CRD is installed.{GENERAL_HELP}"
    ))]
    PreviewListFailed(String),

    #[error("Failed to read preview pod logs: {0}")]
    #[diagnostic(help(
        "The operator serves preview pod output at `previews/logs`. Check that you have `get` \
        on that subresource, and that the operator is running and healthy.{GENERAL_HELP}"
    ))]
    PreviewLogsFailed(String),

    #[error("Failed to delete preview session `{name}`: {reason}")]
    #[diagnostic(help("{GENERAL_HELP}"))]
    PreviewDeleteFailed { name: String, reason: String },

    #[error("Failed to delete preview sessions: {}", .0.join("; "))]
    #[diagnostic(help("{GENERAL_HELP}"))]
    PreviewDeletesFailed(Vec<String>),

    #[error(transparent)]
    #[diagnostic(transparent)]
    PreviewResources(Box<crate::preview::resources::ResourcesError>),

    #[error("No manifests to compare")]
    #[diagnostic(help(
        "Pass manifest files or directories with `--resource <path>` or a Helm chart with \
         `--chart <path>`, or set `feature.preview.spec_resources` or `feature.preview.helm` \
         in your mirrord config."
    ))]
    PreviewResourcesRequired,

    #[error(
        "`--resource` is not supported when the operator runs in management-only multi-cluster \
         mode"
    )]
    #[diagnostic(help(
        "The manifests are compared with the target's live objects using your credentials, in \
         the target's cluster. Start the preview without `--resource`, or against an operator in \
         the target's cluster.{GENERAL_HELP}"
    ))]
    PreviewResourcesManagementOnly,

    #[error("No preview sessions found matching key `{0}`")]
    #[diagnostic(help("Use `mirrord preview status` to see available preview environments."))]
    PreviewNotFound(String),

    #[error("{} not found", .0.display())]
    #[diagnostic(help(
        "`mirrord preview up`, `mirrord preview sync`, `mirrord preview down` and `mirrord preview \
         wake` read the services from a mirrord-up.yaml. Pass another path with `-f <path>`, or \
         create one with `mirrord up init`."
    ))]
    PreviewUpFileNotFound(PathBuf),

    #[error(transparent)]
    #[diagnostic(transparent)]
    PreviewUpConfig(Box<mirrord_up::UpError>),

    #[error(transparent)]
    #[diagnostic(transparent)]
    PreviewUpImages(#[from] mirrord_up::PreviewImageError),

    #[error("no preview environment was started, the checks failed for: {}", .0.join(", "))]
    PreviewUpInvalid(Vec<String>),

    #[error("no key to find preview environments under")]
    #[diagnostic(help(
        "Without `--key` or `MIRRORD_KEY`, the key is the git branch, but on `main`, `master` or \
         without a branch `mirrord preview up` and `mirrord preview sync` use a random key. Pass \
         the key they printed with `--key <key>`."
    ))]
    PreviewFindableKeyRequired,

    #[error("preview environments didn't wake: {}", .0.join(", "))]
    #[diagnostic(help(
        "Run `mirrord preview status` to see the state of each preview, and `mirrord preview \
         logs` to read what its pods printed. A preview that wasn't ready in time may still \
         boot; run `mirrord preview wake` again with a longer `--timeout` to wait for it."
    ))]
    PreviewWakeFailed(Vec<String>),

    #[error(
        "the operator doesn't report how long a preview waits for its pods by default, so `mirrord \
         preview wake` can't tell how long to wait"
    )]
    #[diagnostic(help("Pass `--timeout <seconds>`.{GENERAL_HELP}"))]
    PreviewWakeTimeoutUnknown,

    #[error("preview environments failed to start for: {}", .0.join(", "))]
    #[diagnostic(help(
        "Run the command again with the same key. It replaces the session of every service."
    ))]
    PreviewUpFailed(Vec<String>),

    #[error("preview environments failed to start for: {}", .0.join(", "))]
    #[diagnostic(help(
        "Run the command again with the same key. It reuses the session of a service when that \
         session is live, has the same settings and runs no image of its own, and replaces the \
         other sessions."
    ))]
    PreviewSyncStartFailed(Vec<String>),

    #[error("Session key is required for this command")]
    #[diagnostic(help("Specify the key using --key <key> or set it in your mirrord config file."))]
    SessionKeyRequired,

    /// Errors produced by the `mirrord up` command.
    #[error(transparent)]
    #[diagnostic(transparent)]
    Up(#[from] UpCliError),

    /// Errors produced by the `mirrord tui` command.
    #[error(transparent)]
    #[diagnostic(transparent)]
    Tui(#[from] TuiCliError),

    /// Errors produced by the `mirrord mcp` command.
    #[error(transparent)]
    Mcp(#[from] McpError),

    /// Errors produced by the `mirrord login`, `mirrord logout` and `mirrord whoami` commands.
    #[error(transparent)]
    #[diagnostic(transparent)]
    Login(LoginError),

    /// Errors produced by the `mirrord ui` and `mirrord chaos` commands.
    #[error(transparent)]
    #[diagnostic(transparent)]
    Ui(#[from] UiCliError),

    /// Errors produced by the `mirrord session` command.
    #[error("Session command failed with: {0}")]
    Session(String),

    /// Errors produced by the `mirrord replay` command.
    #[error("Replay command failed with: {0}")]
    Replay(String),

    #[error("Failed to read credentials file: {0}")]
    #[diagnostic(help(
        "Check that `~/.mirrord/credentials` exists and is readable.{GENERAL_HELP}"
    ))]
    CredentialStore(#[from] CredentialStoreError),

    #[error("Failed to subscribe to operator events: {0}")]
    #[diagnostic(help(
        "Please check that the mirrord operator is installed and that your Kubernetes user is \
        allowed to `watch` `events.operator.metalbear.co`.{GENERAL_HELP}"
    ))]
    SubscribeError(String),

    #[error("Cannot stream every session's events from this operator: {0}")]
    #[diagnostic(help(
        "Pass `--key <key>` to stream one session, or upgrade the operator to 3.210.0 or newer \
        to stream them all.{GENERAL_HELP}"
    ))]
    SubscribeAllSessionsUnsupported(String),

    #[error(transparent)]
    ProtocolError(#[from] mirrord_protocol_api::client::ClientError),

    #[error("agent connection dropped: {0}")]
    AgentConnectionDropped(#[from] crate::connector::ConnectionError),
}

impl CliError {
    /// The [`AnalyticsError`] to report when this error failed the connection to the agent.
    pub(crate) fn connect_analytics_error(&self) -> AnalyticsError {
        match self {
            Self::SessionsManagerConnectTimeout => AnalyticsError::SessionsManagerConnectTimeout,
            // The same refusal, found when the connection is made rather than by the check
            // before it.
            Self::SessionsManagerConnect(
                mirrord_sessions_manager_client::SessionsManagerClientError::ServerlessSessionsManagerNotServed(..),
            ) => AnalyticsError::ServerlessSessionsManagerNotServed,
            Self::SessionsManagerConnect(..) | Self::TaskSelectorRefused(..) => {
                AnalyticsError::SessionsManagerConnect
            }
            Self::SessionsManagerUrl(..) => AnalyticsError::SessionsManagerUrl,
            Self::ServerlessSessionsManagerNotServed => {
                AnalyticsError::ServerlessSessionsManagerNotServed
            }
            Self::SessionsManagerCloudUrl(..) => AnalyticsError::SessionsManagerCloudUrl,
            _ => AnalyticsError::AgentConnection,
        }
    }

    /// Here we give more meaning to some errors, instead of just letting them pass as
    /// whatever [`KubeApiError`] we're getting.
    ///
    /// If `error` is not something we're interested in (no need for a special diagnostic message),
    /// then we turn it into a `fallback` [`CliError`].
    pub fn friendlier_error_or_else<F: FnOnce(KubeApiError) -> Self>(
        error: KubeApiError,
        fallback: F,
    ) -> Self {
        match error {
            KubeApiError::KubeError(Error::Auth(AuthError::AuthExecStart(error))) => {
                Self::KubeAuthExecFailed(error)
            }
            // UGH(alex): Type-erased errors are messy, and this one is especially bad.
            // See `kube_service_error_dependency_is_in_sync` for a "what's going on here".
            KubeApiError::KubeError(Error::Service(ref fail))
                if format!("{fail:?}").contains("InvalidCertificate") =>
            {
                Self::InvalidCertificate(error)
            }
            KubeApiError::AgentPodDeleted => Self::AgentPodDeleted,
            KubeApiError::NodeOutOfPods {
                node_name,
                pod_count,
            } => Self::NodeOutOfPods {
                node_name,
                pod_count,
            },
            error => fallback(error),
        }
    }
}

impl From<crate::preview::resources::ResourcesError> for CliError {
    fn from(error: crate::preview::resources::ResourcesError) -> Self {
        Self::PreviewResources(Box::new(error))
    }
}

/// A share error is written for the user, so it isn't framed as a failed config verification.
/// Neither is a refused task filter, which needs no bug report.
impl From<ConfigError> for CliError {
    fn from(error: ConfigError) -> Self {
        match error {
            ConfigError::Share(_) => Self::LocalShare(LocalShareError::Config(error)),
            ConfigError::ConflictAt { setting, message }
                if TASK_SELECTOR_SETTINGS.contains(&setting.as_ref()) =>
            {
                Self::TaskSelectorConfig { setting, message }
            }
            error => Self::ConfigError(error),
        }
    }
}

/// The settings that select a serverless task by its tags, and `operator`, which they require.
const TASK_SELECTOR_SETTINGS: [&str; 3] = ["target.tag_filter", "target.jq_filter", "operator"];

impl From<mirrord_up::UpError> for CliError {
    fn from(error: mirrord_up::UpError) -> Self {
        Self::PreviewUpConfig(Box::new(error))
    }
}

impl From<PreviewSyncError> for CliError {
    fn from(error: PreviewSyncError) -> Self {
        Self::PreviewSyncFailed(Box::new(error))
    }
}

impl From<OperatorApiError> for CliError {
    fn from(value: OperatorApiError) -> Self {
        let status = match &value {
            OperatorApiError::KubeError {
                error: Error::Api(status),
                ..
            }
            | OperatorApiError::StatusFailure { status, .. } => Some(status.as_ref()),
            _ => None,
        };
        if let Some(gate) = status.and_then(PaidFeatureGate::from_status) {
            return Self::PaidFeatureRequiresPlan { gate };
        }
        if let Some(status) = status
            && status.reason == LOCAL_SHARE_REJECTED_REASON
        {
            return Self::LocalShare(LocalShareError::Operator(status.message.clone()));
        }
        if value.is_sessions_manager_not_served() {
            return Self::ServerlessSessionsManagerNotServed;
        }

        match value {
            OperatorApiError::BranchCreationFailed { operation, message } => {
                Self::OperatorBranchCreationFailed(operation, message)
            }
            OperatorApiError::UnsupportedFeature {
                feature,
                operator_version,
            } => Self::FeatureNotSupportedInOperatorError {
                feature: feature.to_string(),
                operator_version,
            },
            OperatorApiError::FeatureDisabled { feature } => Self::FeatureDisabledInOperatorError {
                feature: feature.to_string(),
                enable_hint: match feature.helm_values() {
                    [] => String::new(),
                    values => {
                        let sets = values
                            .iter()
                            .map(|value| format!("--set {value}=true"))
                            .collect::<Vec<_>>()
                            .join(" ");
                        format!(
                            " in the operator Helm chart, e.g. `helm upgrade mirrord-operator \
                             metalbear/mirrord-operator --reuse-values {sets}`"
                        )
                    }
                },
            },
            OperatorApiError::LocalFeatureNotLicensed { feature, gate } => {
                let key = &gate.feature_config_key;
                // A Team gate means a Free license: the operator gives Team gates only to features
                // that the Team plan allows. `KeylessCi` is the exception, denied to Enterprise with
                // a Team gate, but it has no config key, so it never reaches this message.
                let summary = match gate.required_plan {
                    RequiredPlan::Team => format!(
                        "Feature `{feature}` (`{key}`) isn't included in the mirrord Free plan. It \
                         needs a mirrord Team or Enterprise plan."
                    ),
                    required_plan => format!(
                        "Feature `{feature}` (`{key}`) isn't included in the operator's mirrord \
                         license. It needs a mirrord {required_plan} plan."
                    ),
                };
                Self::LocalPaidFeatureRequiresPlan {
                    feature,
                    gate,
                    summary,
                }
            }
            OperatorApiError::FeatureNotLicensed { gate } => Self::PaidFeatureRequiresPlan { gate },
            OperatorApiError::CreateKubeClient(e) => {
                Self::friendlier_error_or_else(e, Self::CreateKubeApiFailed)
            }
            OperatorApiError::Access(error) => error.into(),
            OperatorApiError::ConnectRequestBuildError(e) => Self::ConnectRequestBuildError(e),
            OperatorApiError::InvalidBaggageHeader(error) => Self::InvalidBaggageHeader(error),
            OperatorApiError::KubeError {
                error: Error::Api(status),
                operation: OperatorOperation::PreparingClientCertificate,
            } if status.code == StatusCode::FORBIDDEN => {
                Self::OperatorClientCertForbidden(status.message)
            }
            OperatorApiError::KubeError {
                error: Error::Api(status),
                operation: OperatorOperation::PreparingClientCertificate,
            } if status.code == StatusCode::NOT_FOUND => {
                Self::OperatorClientCertResourceNotFound(status.message)
            }
            OperatorApiError::KubeError {
                error: Error::Api(status),
                operation,
            } if status.code == StatusCode::FORBIDDEN => {
                Self::OperatorApiForbidden(operation, status.message)
            }
            OperatorApiError::KubeError {
                error: Error::Auth(AuthError::AuthExecStart(error)),
                ..
            }
            | OperatorApiError::KubeApi(KubeApiError::KubeError(Error::Auth(
                AuthError::AuthExecStart(error),
            ))) => Self::KubeAuthExecFailed(error),
            OperatorApiError::KubeError { error, operation } => {
                Self::OperatorApiFailed(operation, error)
            }
            OperatorApiError::StatusFailure { operation, status }
                if status.code == StatusCode::FORBIDDEN =>
            {
                Self::OperatorApiForbidden(operation, status.message)
            }
            OperatorApiError::StatusFailure { operation, status } => {
                Self::OperatorApiFailed(operation, Error::Api(status))
            }
            OperatorApiError::NoLicense => Self::OperatorLicenseExpired,
            OperatorApiError::ClientCertError(error) => Self::OperatorClientCertError(error),
            OperatorApiError::FetchedUnknownTargetType(error) => {
                Self::OperatorReturnedUnknownTargetType(error.0)
            }
            OperatorApiError::KubeApi(error) => Self::OperatorTargetResolution(error),
            OperatorApiError::ParseInt(error) => Self::ParseInt(error),
            OperatorApiError::CopiedTargetFailed { message } => {
                Self::OperatorCopyTargetFailed { message }
            }
            OperatorApiError::OperationTimeout { operation } => Self::OperatorOperationTimeout {
                operation: operation.to_string(),
            },
            OperatorApiError::InvalidBackoff(fail) => Self::InvalidBackoff(fail.to_string()),
            OperatorApiError::ApiKey(fail) => Self::ApiKey(fail),
            OperatorApiError::SerdeJson(fail) => Self::JsonSerializeError(fail),
            OperatorApiError::TargetResolutionFailed(msg) => {
                Self::OperatorTargetResolution(KubeApiError::MalformedResource(msg))
            }
            OperatorApiError::UnsupportedTargetConfig(msg) => Self::UnsupportedTargetConfig(msg),
            OperatorApiError::LocalShare(msg) => Self::LocalShare(LocalShareError::Operator(msg)),
            OperatorApiError::CredentialSecretCreation(msg) => {
                Self::OperatorBranchCreationFailed(OperatorOperation::DbBranching, msg)
            }
            OperatorApiError::SplitConfigDbBranches(msg) => Self::SplitConfigDbBranches(msg),
            OperatorApiError::SplitConfigCopyModeNotAllowed(msg) => {
                Self::SplitConfigCopyModeNotAllowed(msg)
            }
            OperatorApiError::ResolvedDbBranchesInvalid(error) => {
                Self::ResolvedDbBranchesInvalid(error)
            }
            error @ OperatorApiError::SplitConfigDbBranchEntry { .. } => {
                Self::SplitConfigDbBranches(error.to_string())
            }
            error @ (OperatorApiError::SplitConfigMigrationsEntry { .. }
            | OperatorApiError::SplitConfigMigrationsNeedEntryId { .. }
            | OperatorApiError::SplitConfigMigrationsInvalid { .. }
            | OperatorApiError::SplitConfigMigrationsEntryWithoutName { .. }) => {
                Self::SplitConfigMigrations(error.to_string())
            }
            OperatorApiError::BranchCopyModeMismatch {
                branch_id,
                existing_mode,
                requested_mode,
                created_by,
            } => Self::BranchCopyModeMismatch {
                branch_id,
                existing_mode,
                requested_mode,
                created_by,
            },
            OperatorApiError::PreviewSecretMountCreation(msg) => {
                Self::PreviewSecretMountFailed(msg)
            }
            OperatorApiError::MigrationsRead { path, error } => Self::OperatorBranchCreationFailed(
                OperatorOperation::DbBranching,
                format!("failed to read branch migrations from {path}: {error}"),
            ),
            OperatorApiError::MigrationsTooLarge { path, size, limit } => {
                Self::OperatorBranchCreationFailed(
                    OperatorOperation::DbBranching,
                    format!("migrations archive {path} too large: {size}/{limit} bytes"),
                )
            }
        }
    }
}

impl From<ProtocolError> for CliError {
    fn from(e: ProtocolError) -> Self {
        Self::InitialAgentCommFailed(e.to_string())
    }
}

/// Prints the Kubernetes environment of the run to stderr, right before the final CLI error.
///
/// The environment is not part of the miette report, because miette wraps the report to the
/// terminal width and would split long context names, server URLs and config paths.
pub(crate) fn print_run_kube_environment(all_namespaces: bool) {
    if let Some(environment) = take_run_kube_environment(all_namespaces) {
        eprintln!("{}", kube_environment_block(&environment));
    }
}

/// The environment rows under a heading, followed by a blank line before the error.
fn kube_environment_block(environment: &RunKubeEnvironment) -> String {
    let mut block = String::from("Kubernetes environment:\n");
    for row in environment.to_string().lines() {
        block.push(' ');
        block.push_str(row);
        block.push('\n');
    }
    block
}

impl std::fmt::Display for RunKubeEnvironment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { inputs, resolved } = self;

        let config = match &inputs.config_source {
            ConfigSource::None => "(none)",
            ConfigSource::File(path) => path.as_str(),
            ConfigSource::MirrordUp => "(from mirrord up)",
        };

        // Under an operator login there is no context or cluster to show: the run went to the
        // operator's URL, and the namespace is whatever the config named.
        if let Some(host) = &inputs.operator_login {
            let login = format!("{host} (SSO login)");
            let namespace = match &inputs.namespace {
                RunNamespace::All => "(all)",
                RunNamespace::Named(namespace) => namespace.as_str(),
                RunNamespace::KubeDefault => "(operator default)",
            };
            return write_rows(
                f,
                &[
                    ("operator", login.as_str()),
                    ("namespace", namespace),
                    ("config", config),
                ],
            );
        }

        let (context, cluster, server) = match resolved {
            Some(environment) => {
                let cluster = match (&environment.cluster, &environment.context) {
                    (Some(cluster), _) => cluster.as_str(),
                    (None, Some(_)) => "(unknown, context not found in kubeconfig)",
                    (None, None) => "(none)",
                };
                (
                    environment.context.as_deref().unwrap_or("(none)"),
                    cluster,
                    environment.server.as_deref(),
                )
            }
            None => (
                inputs.kube_context.as_deref().unwrap_or("(unknown)"),
                "(unknown)",
                None,
            ),
        };
        let mut rows = vec![("context", context), ("cluster", cluster)];
        if let Some(server) = server {
            rows.push(("server", server));
        }

        let namespace = match (&inputs.namespace, resolved) {
            (RunNamespace::All, _) => "(all)",
            (RunNamespace::Named(namespace), _) => namespace.as_str(),
            (
                RunNamespace::KubeDefault,
                Some(KubeEnvironment {
                    cluster: Some(_),
                    namespace,
                    ..
                }),
            ) => namespace.as_deref().unwrap_or("default"),
            (RunNamespace::KubeDefault, _) => "(unknown)",
        };
        rows.push(("namespace", namespace));

        if let Some(kubeconfig) = &inputs.kubeconfig {
            rows.push(("kubeconfig", kubeconfig));
        }
        rows.push(("config", config));

        write_rows(f, &rows)
    }
}

/// Writes labeled rows with the values aligned under each other.
fn write_rows(f: &mut std::fmt::Formatter<'_>, rows: &[(&str, &str)]) -> std::fmt::Result {
    let width = rows
        .iter()
        .map(|(label, _)| label.len() + 1)
        .max()
        .unwrap_or_default();
    let lines = rows
        .iter()
        .map(|(label, value)| format!(" {:<width$}  {value}", format!("{label}:")))
        .collect::<Vec<_>>();
    f.write_str(&lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use std::{
        net::{Ipv4Addr, SocketAddr},
        sync::Arc,
    };

    use http_body_util::Full;
    use hyper::{
        Request, Response,
        body::{Bytes, Incoming},
        service::service_fn,
    };
    use hyper_util::{
        rt::{TokioExecutor, TokioIo},
        server::conn::auto::Builder,
    };
    use k8s_openapi::api::core::v1::Pod;
    use kube::{Api, api::ListParams};
    use rustls::{
        ServerConfig,
        crypto::aws_lc_rs::default_provider,
        pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    };
    use tokio::{net::TcpListener, sync::Notify};
    use tokio_rustls::TlsAcceptor;

    /// With this test we're trying to `assert` that our [`kube`] crate is (somewhat)
    /// version-synced with [`rustls`]. To give a friendlier error message on kube requests
    /// when there's a certificate problem, we must dig down into the [`kube::Error`].
    ///
    /// Certificate errors come under the [`kube::Error::Service`] variant, which holds
    /// a very annoying type-erased boxed error. Trying to `downcast` this is messy, so
    /// instead we check the debug message of the error.
    ///
    /// We want this error (or something similar) to happen:
    ///
    /// `Service(hyper_util::client::legacy::Error(Connect, Custom { kind: Other, error: Custom {
    /// kind: InvalidData, error: InvalidCertificate(Expired) } }))`.
    ///
    /// The part that we care about is the `InvalidCertificate`, the rest is not relevant.
    ///
    /// This test may fail if [`rustls`] changes the `error: InvalidCertificate` message,
    /// or any of the upper errors change.
    ///
    /// Relying on the `Debug` string version of the error, as the `Display` version is
    /// just a generic `ServiceError: client error (Connect)`.
    #[tokio::test]
    async fn kube_service_error_dependency_is_in_sync() {
        use kube::{Client, Config};

        let provider = default_provider();
        provider.install_default().unwrap();

        let notify = Arc::new(Notify::new());
        let wait_notify = notify.clone();

        tokio::spawn(async move {
            run_hyper_tls_server(notify).await;
        });

        // Wait until the server is listening before we start connecting.
        wait_notify.notified().await;

        let kube_config = Config::new("https://127.0.0.1:9669".parse().unwrap());
        let client = Client::try_from(kube_config).unwrap();

        // Manage pods
        let pods: Api<Pod> = Api::default_namespaced(client);

        let lp = ListParams::default().fields(&format!("legend={}", "hank"));

        let list = pods.list(&lp).await;
        assert!(
            list.as_ref()
                .is_err_and(|fail| { format!("{fail:?}").contains("InvalidCertificate") }),
            "We were expecting an error with `InvalidCertificate`, but got {list:?}!"
        );
    }

    /// Creates an [`hyper`] server with a broken certificate and a _catch-all_ route on
    /// `localhost:9669`.
    ///
    /// The certificate is generated here with [`rcgen::generate_simple_self_signed`].
    async fn run_hyper_tls_server(notify: Arc<Notify>) {
        use rcgen::generate_simple_self_signed;

        let addr = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 9669);

        let incoming = TcpListener::bind(&addr).await.unwrap();

        // Generate a certificate that should not work with kube.
        let cert_key = generate_simple_self_signed(vec!["mieszko.i".to_owned()]).unwrap();
        let cert_pem = cert_key.cert.pem().into_bytes();
        let cert = CertificateDer::from_pem_slice(&cert_pem).unwrap();

        let key_pem = cert_key.signing_key.serialize_pem().into_bytes();
        let key = PrivateKeyDer::from_pem_slice(&key_pem).unwrap();

        // Build TLS configuration.
        let mut server_config = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)
            .unwrap();

        server_config.alpn_protocols =
            vec![b"h2".to_vec(), b"http/1.1".to_vec(), b"http/1.0".to_vec()];
        let tls_acceptor = TlsAcceptor::from(Arc::new(server_config));

        /// Catch-all handler, we don't care about the response, any request is supposed
        /// to fail due to `InvalidCertificate`.
        async fn handle_any_route(
            _: Request<Incoming>,
        ) -> Result<Response<Full<Bytes>>, hyper::Error> {
            Ok(Response::new(Full::default()))
        }

        let service = service_fn(handle_any_route);

        // We're ready for the client side to start.
        notify.notify_waiters();
        let (tcp_stream, _remote_addr) = incoming.accept().await.unwrap();

        let tls_acceptor = tls_acceptor.clone();
        tokio::spawn(async move {
            let tls_stream = tls_acceptor.accept(tcp_stream).await.unwrap();

            Builder::new(TokioExecutor::new())
                .serve_connection(TokioIo::new(tls_stream), service)
                .await
                .unwrap();
        });
    }
}

#[cfg(test)]
mod preview_logs_tests {
    use super::*;

    fn pod_logs(pod: &str, logs: &str) -> PreviewPodLogs {
        PreviewPodLogs {
            cluster: None,
            pod: pod.to_owned(),
            container: "app".to_owned(),
            logs: logs.to_owned(),
        }
    }

    /// On a fleet the pod name alone does not say where it ran, and the same workload runs
    /// under the same name in every cluster.
    #[test]
    fn fanned_out_logs_name_their_cluster() {
        let mut entry = pod_logs("web-abc", "boom\n");
        entry.cluster = Some("eu-west".to_owned());

        assert!(format_preview_logs(&[entry]).ends_with("[eu-west/web-abc/app]\nboom"));
    }

    #[test]
    fn no_logs_render_to_nothing() {
        assert_eq!(format_preview_logs(&[]), "");
    }

    /// A pod that printed nothing must not produce a header: an empty block under a pod name
    /// reads as a log that went missing, when the fact worth showing is that the container
    /// died silently.
    #[test]
    fn silent_pods_are_dropped() {
        assert_eq!(format_preview_logs(&[pod_logs("a", "   \n")]), "");

        assert!(
            format_preview_logs(&[pod_logs("quiet", ""), pod_logs("loud", "boom\n")])
                .ends_with("[loud/app]\nboom")
        );
    }

    /// Replicas are reported separately, so the rendering has to name each pod and keep them
    /// apart - a concatenated blob would read as one container's output.
    #[test]
    fn each_pod_is_labelled_and_separated() {
        assert!(
            format_preview_logs(&[pod_logs("one", "first\n"), pod_logs("two", "second\n")])
                .ends_with("[one/app]\nfirst\n\n[two/app]\nsecond")
        );
    }

    /// The block only makes sense under a header saying what it is.
    #[test]
    fn rendered_logs_carry_a_header() {
        assert!(
            format_preview_logs(&[pod_logs("one", "first\n")])
                .starts_with("\n\nlast output from the preview pods:\n\n")
        );
    }
}

#[cfg(test)]
mod kube_environment_tests {

    use super::*;
    use crate::kube::RunKubeInputs;

    fn staging() -> KubeEnvironment {
        KubeEnvironment {
            context: Some("staging-eu".to_owned()),
            cluster: Some("gke_proj_staging".to_owned()),
            server: Some("https://34.1.2.3".to_owned()),
            namespace: Some("team".to_owned()),
        }
    }

    fn inputs() -> RunKubeInputs {
        RunKubeInputs {
            config_source: ConfigSource::File("./.mirrord/mirrord.json".to_owned()),
            kube_context: Some("staging-eu".to_owned()),
            namespace: RunNamespace::Named("payments".to_owned()),
            ..Default::default()
        }
    }

    fn render(inputs: RunKubeInputs, resolved: KubeEnvironment) -> String {
        RunKubeEnvironment {
            inputs,
            resolved: Some(resolved),
        }
        .to_string()
    }

    #[test]
    fn environment_is_aligned() {
        assert_eq!(
            render(inputs(), staging()),
            [
                " context:    staging-eu",
                " cluster:    gke_proj_staging",
                " server:     https://34.1.2.3",
                " namespace:  payments",
                " config:     ./.mirrord/mirrord.json",
            ]
            .join("\n")
        );
    }

    /// A run under an operator login never read a kubeconfig, so the block names the operator it
    /// went to instead of a context and cluster it does not have.
    #[test]
    fn login_environment_names_the_operator_and_no_kubeconfig() {
        let block = RunKubeEnvironment {
            inputs: RunKubeInputs {
                operator_login: Some("mirrord.corp.example.com".to_owned()),
                ..inputs()
            },
            resolved: None,
        }
        .to_string();

        assert_eq!(
            block,
            [
                " operator:   mirrord.corp.example.com (SSO login)",
                " namespace:  payments",
                " config:     ./.mirrord/mirrord.json",
            ]
            .join("\n")
        );
    }

    #[test]
    fn namespace_defaults_to_kube_context_namespace() {
        let block = render(RunKubeInputs::default(), staging());

        assert!(block.contains("namespace:  team"), "{block}");
        assert!(block.contains("config:     (none)"), "{block}");
    }

    #[test]
    fn all_namespaces() {
        let block = render(
            RunKubeInputs {
                namespace: RunNamespace::All,
                ..inputs()
            },
            staging(),
        );

        assert!(block.contains("namespace:  (all)"), "{block}");
    }

    #[test]
    fn config_from_mirrord_up() {
        let block = render(
            RunKubeInputs {
                config_source: ConfigSource::MirrordUp,
                ..inputs()
            },
            staging(),
        );

        assert!(block.contains("config:     (from mirrord up)"), "{block}");
    }

    #[test]
    fn missing_context() {
        let missing = KubeEnvironment {
            context: Some("staging-eu".to_owned()),
            ..Default::default()
        };

        let block = render(RunKubeInputs::default(), missing);

        let cluster = block
            .lines()
            .find(|line| line.contains("cluster:"))
            .unwrap();
        assert!(
            cluster.contains("(unknown, context not found in kubeconfig)"),
            "{block}"
        );
        assert!(block.contains("namespace:  (unknown)"), "{block}");
    }

    /// Long EKS names must stay whole, so they can be copied from the output.
    #[test]
    fn block_keeps_long_values_whole() {
        let eks = "arn:aws:eks:us-east-1:123456789012:cluster/production-cluster";
        let server = "https://0123456789ABCDEF0123456789ABCDEF.gr7.us-east-1.eks.amazonaws.com";
        let block = kube_environment_block(&RunKubeEnvironment {
            inputs: inputs(),
            resolved: Some(KubeEnvironment {
                context: Some(eks.to_owned()),
                cluster: Some(eks.to_owned()),
                server: Some(server.to_owned()),
                namespace: None,
            }),
        });

        assert_eq!(
            block,
            [
                "Kubernetes environment:".to_owned(),
                format!("  context:    {eks}"),
                format!("  cluster:    {eks}"),
                format!("  server:     {server}"),
                "  namespace:  payments".to_owned(),
                "  config:     ./.mirrord/mirrord.json".to_owned(),
                String::new(),
            ]
            .join("\n")
        );
    }
}

impl From<ActiveLoginError> for CliError {
    /// An expired login is the same refusal the operator client gives, so one message covers both
    /// the config check and the client; a store that cannot be read is a login store error.
    fn from(error: ActiveLoginError) -> Self {
        match error {
            ActiveLoginError::Expired(expired) => Self::OperatorLoginExpired(expired),
            ActiveLoginError::Store(error) => Self::Login(LoginError::Store(error)),
        }
    }
}

impl From<OperatorAccessError> for CliError {
    /// An expired login gets its own variant, which carries the code the IDE extensions match on.
    fn from(error: OperatorAccessError) -> Self {
        match error {
            OperatorAccessError::Expired(expired) => Self::OperatorLoginExpired(expired),
            other => Self::OperatorAccess(other),
        }
    }
}

impl From<LoginError> for CliError {
    /// An operator whose license lacks SSO is reported like every other paid feature, with the
    /// plan to ask for; the rest of the login errors speak for themselves.
    fn from(error: LoginError) -> Self {
        match error {
            LoginError::NotLicensed(gate) => Self::PaidFeatureRequiresPlan { gate },
            error => Self::Login(error),
        }
    }
}

#[cfg(test)]
mod login_expired_tests {
    use miette::JSONReportHandler;
    use mirrord_operator::{client::access::OperatorAccessError, sso::LoginExpired};

    use super::*;

    fn expired() -> LoginExpired {
        LoginExpired {
            host: "mirrord.corp.example.com".to_owned(),
            url: "https://mirrord.corp.example.com".to_owned(),
        }
    }

    /// The error as the IDE extensions read it: the JSON miette prints on stderr for `ls`, `ext`
    /// and `container-ext`.
    fn ide_json(error: &CliError) -> serde_json::Value {
        let mut rendered = String::new();
        JSONReportHandler::new()
            .render_report(&mut rendered, error)
            .unwrap();
        serde_json::from_str(&rendered).unwrap()
    }

    /// The IDE extensions offer a Log in action when the JSON error carries this code, whichever
    /// way the expiry reached the CLI: the config check reading the store, or the operator client.
    /// The message stays the sentence the developer reads.
    #[test]
    fn expired_login_reports_its_code_to_the_ides() {
        for error in [
            CliError::from(ActiveLoginError::Expired(expired())),
            CliError::from(OperatorAccessError::Expired(expired())),
            CliError::from(OperatorApiError::Access(OperatorAccessError::Expired(
                expired(),
            ))),
        ] {
            let json = ide_json(&error);
            assert_eq!(
                json.get("code").and_then(serde_json::Value::as_str),
                Some("mirrord::login_expired")
            );
            assert_eq!(
                json.get("message").and_then(serde_json::Value::as_str),
                Some(
                    "Your login to mirrord.corp.example.com expired. Run mirrord login --url \
                     https://mirrord.corp.example.com."
                )
            );
        }
    }

    /// Only an expiry gets the code: a Log in action does not fix `operator: false`.
    #[test]
    fn other_login_refusals_carry_no_code() {
        let json = ide_json(&CliError::from(OperatorAccessError::OperatorDisabled {
            host: "mirrord.corp.example.com".to_owned(),
            url: "https://mirrord.corp.example.com".to_owned(),
        }));
        assert!(json.get("code").is_none(), "{json}");
    }
}
