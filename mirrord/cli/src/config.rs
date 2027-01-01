#![deny(missing_docs)]

#[cfg(not(target_os = "windows"))]
use std::os::unix::ffi::OsStringExt;
use std::{
    borrow::Cow,
    collections::HashMap,
    ffi::{OsStr, OsString},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    num::NonZeroU16,
    ops::Not,
    path::PathBuf,
    str::FromStr,
    sync::Arc,
    time::Duration,
};

use clap::{ArgGroup, Args, CommandFactory, Parser, Subcommand, ValueEnum, ValueHint};
use clap_complete::Shell;
pub use mirrord_config::container::ContainerRuntime;
use mirrord_config::{
    LayerConfig, env_key,
    feature::{
        env::{
            MIRRORD_OVERRIDE_ENV_FILE_ENV, MIRRORD_OVERRIDE_ENV_VARS_EXCLUDE_ENV,
            MIRRORD_OVERRIDE_ENV_VARS_INCLUDE_ENV,
        },
        preview::PreviewTtl,
    },
    target::TargetType,
};
#[cfg(windows)]
use mirrord_layer_lib::process::windows::injection::{
    InjectionMethod, MIRRORD_INJECTION_METHOD_ENV,
};
use strum_macros::Display;
use thiserror::Error;
use url::Url;

use crate::{
    config::{ci::CiArgs, global_config::GlobalConfigArgs},
    preview::split_targetless_service,
    subscribe::EventStreamOptions,
};

pub(crate) mod ci;
pub(crate) mod global_config;

/// Macro to automatically handle Windows unsupported commands.
/// Usage: `windows_unsupported!(args, "command_name", { command_execution })`
#[macro_export]
macro_rules! windows_unsupported {
    ($args:expr, $command_name:literal, $block:block) => {{
        // we use cfg! to prevent rust from optimizing out $block which forces us to
        // cfg(not(windows))  existing pieces of compilable code, used but unix but
        // currently not windows,  which'll be used by windows in the future (currently
        // assumed as untested but compilable)
        if cfg!(target_os = "windows") {
            return Err($crate::error::CliError::UnsupportedOnWindows(
                $command_name.to_string(),
            ));
        }
        $block
    }};
}

#[derive(Debug, Parser)]
#[command(
    // Otherwise clap names the command after the package, `mirrord-cli`, which `--version` shows.
    name = "mirrord",
    author,
    version,
    about,
    long_about = r#"
Encountered an issue? Have a feature request?
Join our Slack at https://metalbear.com/slack , create a GitHub issue at https://github.com/metalbear-co/mirrord/issues/new/choose, or email as at hi@metalbear.com"#
)]
pub(super) struct Cli {
    #[command(subcommand)]
    pub(super) commands: Commands,
}

impl Cli {
    /// Builds a command definition without subcommands hidden from the top-level help.
    ///
    /// `clap_complete` includes hidden subcommands in generated completion scripts, so it cannot
    /// consume the regular command definition directly.
    pub(super) fn command_for_completions() -> clap::Command {
        let command = Self::command();
        let visible_subcommands = command
            .get_subcommands()
            .filter(|subcommand| subcommand.is_hide_set().not())
            .cloned()
            .collect::<Vec<_>>();

        clap::Command::new("mirrord")
            .author(env!("CARGO_PKG_AUTHORS"))
            .version(env!("CARGO_PKG_VERSION"))
            .about(env!("CARGO_PKG_DESCRIPTION"))
            .subcommands(visible_subcommands)
    }
}

#[derive(Debug, Subcommand)]
pub(super) enum Commands {
    /// Create and run a new container from an image with mirrord loaded (unstable).
    Container(Box<ContainerArgs>),

    /// Execute a binary using mirrord: intercept remote traffic, provide access to remote
    /// resources (network, files) and environment variables.
    Exec(Box<ExecArgs>),

    /// Print incoming tcp traffic of specific ports from remote target.
    #[cfg_attr(target_os = "windows", command(hide = true))]
    Dump(Box<DumpArgs>),

    /// Generate shell completions for the provided shell.
    /// Supported shells: bash, elvish, fish, powershell, zsh
    Completions(CompletionsArgs),

    /// Called from `mirrord exec`/`mirrord ext`.
    ///
    /// Extracts mirrord-layer lib (which is compiled into the mirrord CLI binary)
    /// to a file, so that it can be used with
    /// `INJECTION_ENV_VAR`.
    #[command(hide = true)]
    Extract { path: String },

    /// Execute a command related to the mirrord Operator.
    #[cfg_attr(target_os = "windows", command(hide = true))]
    Operator(Box<OperatorArgs>),

    /// List available mirrord targets in the cluster.
    #[command(hide = true, name = "ls")]
    ListTargets(Box<ListTargetArgs>),

    /// Spawned by the IDE extensions.
    ///
    /// Works like [`Commands::Container`],
    /// but doesn't run the command until completion.
    ///
    /// Instead, it prepares the agent and mirrord proxies,
    /// prints data required by the extension,
    /// and waits for the external proxy to finish.
    #[command(hide = true, name = "container-ext")]
    ExtensionContainer(Box<ExtensionContainerArgs>),

    /// Spawned by the IDE extensions.
    ///
    /// Works like [`Commands::Exec`],
    /// but doesn't exec into the user command.
    ///
    /// Instead, it prepares the agent and `mirrord intproxy`,
    /// prints data required by the extension,
    /// and waits for the internal proxy to finish.
    #[command(hide = true, name = "ext")]
    ExtensionExec(Box<ExtensionExecArgs>),

    /// Spawned by [`Commands::ExtensionContainer`] or [`Commands::Container`].
    ///
    /// Acts as a proxy between the [`Commands::InternalProxy`] sidecar container
    /// and the agent/operator.
    #[command(hide = true, name = "extproxy")]
    ExternalProxy {
        /// Port on which the extproxy will accept connections.
        #[arg(long, default_value_t = 0)]
        port: u16,
        /// Debug arguments.
        ///
        /// These are passed only for visibility in `ps` output,
        /// to improve debugging experience.
        ///
        /// Should not be used from within the extproxy itself.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, hide = true)]
        _debug_args: Vec<OsString>,
    },

    /// Spawned:
    /// 1. Natively by [`Commands::ExtensionExec`]/[`Commands::Exec`],
    /// 2. In a container by [`Commands::ExtensionContainer`]/[`Commands::Container`].
    ///
    /// Acts as a proxy between multiple mirrord-layer instances
    /// and the agent/operator.
    #[command(hide = true, name = "intproxy")]
    InternalProxy {
        /// Port on which the intproxy will accept connections.
        #[arg(long, default_value_t = 0)]
        port: u16,

        /// Directory of the CI session that `mirrord ci start` starts this internal proxy for.
        ///
        /// With it, the intproxy records its pid in that session's state, so that
        /// `mirrord ci stop` can find it, and handles the `SIGTERM` that `mirrord ci stop` sends it
        /// by shutting down gracefully.
        #[arg(long, value_name = "SESSION_DIR")]
        mirrord_for_ci: Option<PathBuf>,

        /// Debug arguments.
        ///
        /// These are passed only for visibility in `ps` output,
        /// to improve debugging experience.
        ///
        /// Should not be used from within the intproxy itself.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, hide = true)]
        _debug_args: Vec<OsString>,
    },

    /// Spawned once per session by an `exec`/`container`/extension run on Windows.
    ///
    /// Holds a handle to each registered layer'd process, writes an out-of-process minidump on a
    /// crash signal, and detects abnormal process death (the external-kill case where no in-process
    /// handler fires).
    #[cfg(windows)]
    #[command(hide = true, name = "crash-monitor")]
    CrashMonitor {
        /// Port on which the monitor accepts layer registrations.
        #[arg(long, default_value_t = 0)]
        port: u16,

        /// The root CLI process id, recorded for the process-tree report.
        #[arg(long, default_value_t = 0)]
        root_pid: u32,

        /// Debug arguments.
        ///
        /// Passed only so the monitor's command line is self-describing in a process listing
        /// (Process Explorer), to aid debugging. Never read.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, hide = true)]
        _debug_args: Vec<OsString>,
    },

    /// Forward local ports to hosts available from the cluster
    /// or intercept traffic and direct it to local ports (unstable).
    #[command(name = "port-forward")]
    PortForward(Box<PortForwardArgs>),

    /// Manage database branching.
    #[command(name = "db-branches")]
    DbBranches(Box<DbBranchesArgs>),

    /// Browse the status of active queue-splitting sessions.
    #[command(name = "queues", visible_alias = "qs")]
    Queues(Box<QueuesArgs>),

    /// Verify config file without starting mirrord.
    ///
    /// Called from the IDE extensions.
    #[command(hide = true)]
    VerifyConfig(VerifyConfigArgs),

    /// Try out mirrord for Teams.
    #[cfg_attr(target_os = "windows", command(hide = true))]
    Teams,

    /// Diagnose mirrord setup.
    Diagnose(Box<DiagnoseArgs>),

    /// Run mirrord vpn (alpha).
    #[command(hide = true)]
    Vpn(Box<VpnArgs>),

    /// Subscribe to the mirrord newsletter.
    Newsletter,

    /// Execute a command related to mirrord CI.
    #[cfg_attr(target_os = "windows", command(hide = true))]
    Ci(Box<CiArgs>),

    /// Inspect or change global mirrord configuration at `~/.mirrord/mirrord.json`.
    #[command(name = "config")]
    GlobalConfig(Box<GlobalConfigArgs>),

    /// Manage preview environments (requires operator).
    #[cfg_attr(target_os = "windows", command(hide = true))]
    Preview(Box<PreviewArgs>),

    /// Stream operator interception events for a session as JSON (requires operator).
    Subscribe(Box<SubscribeArgs>),

    /// Run mirrord sessions for services defined in `mirrord-up.yaml`.
    Up(Box<UpArgs>),

    /// Run AWS Lambda handlers locally for a Lambda target (unstable).
    #[command(hide = true)] // the Lambda layer that delivers invocations isn't released yet
    Lambda(Box<LambdaArgs>),

    /// Fix issues related to mirrord.
    Fix(FixArgs),

    /// Log in to a mirrord operator with your identity provider, or to mirrord Cloud.
    ///
    /// Opens the browser to sign in, and saves the login locally. An operator login is valid
    /// for 24 hours and becomes the operator mirrord uses.
    Login(Box<LoginArgs>),

    /// Log out of a mirrord operator or of mirrord Cloud.
    ///
    /// Removes the saved login. If it was the operator in use, mirrord switches to the most
    /// recent operator login that has not expired, or back to your kubeconfig.
    Logout(Box<LogoutArgs>),

    /// Show which operator mirrord uses, your other operator logins and your mirrord Cloud login.
    Whoami(WhoamiArgs),

    /// Attach mirrord layer to an already-running process by PID.
    ///
    /// Used by IDE extensions that spawn a process with mirrord env vars
    /// already configured, then request the CLI to inject the layer DLL.
    #[cfg(windows)]
    #[command(hide = true)]
    Attach(AttachArgs),

    /// Process In The Middle: create a target process suspended, inject the
    /// mirrord layer DLL, and resume execution.
    ///
    /// Used by IDE extensions that cannot start the target process in a
    /// suspended state themselves (e.g. IntelliJ run configurations). Like
    /// `attach`, this assumes intproxy and the rest of the session have
    /// already been set up by the plugin via `mirrord ext`; `pitm` itself
    /// does no k8s or agent work. The plugin prepends `mirrord pitm --` to
    /// the user command line and delivers the child's mirrord environment
    /// through a single side-channel env var (`MIRRORD_CHILD_ENV`,
    /// base64-encoded JSON with `set` and `unset` keys), which `pitm`
    /// extracts and applies to the child process's environment. `pitm`
    /// owns the child lifecycle end-to-end, so there is no race between
    /// process start and layer injection.
    #[cfg(windows)]
    #[command(hide = true)]
    Pitm(PitmArgs),

    /// Launch the mirrord terminal interface.
    ///
    /// Browse the targets, sessions, queue splits, branch databases and preview environments on the
    /// cluster the current kubecontext points at, and open a shell alongside them.
    Tui,

    /// Serve the mirrord MCP server over stdio, for AI agents.
    ///
    /// Register it in an MCP client (Claude Code, Cursor, VS Code, ...) as the command
    /// `mirrord mcp`.
    Mcp,

    /// Launch the mirrord local UI. Respects the `$BROWSER` env var.
    ///
    /// Watches active mirrord sessions and displays a web dashboard showing
    /// real-time events (file operations, DNS queries, HTTP requests, etc.)
    /// from all running mirrord sessions.
    Ui {
        /// Subcommand to use with `mirrord ui`.
        #[command(subcommand)]
        command: Option<UiSubcommand>,

        #[clap(flatten)]
        args: Box<UiCommonArgs>,
    },

    /// Launch the onboarding wizard, which generates a `mirrord-up.yaml`.
    ///
    /// A web app that asks the same questions as `mirrord up init` and writes the same file, which
    /// you run with `mirrord up -f <file>`. Requires a connection to the cluster. Also starts the
    /// local mirrord daemon and opens its Web UI.
    Wizard {
        /// Disable telemetry. See <https://github.com/metalbear-co/mirrord/blob/main/TELEMETRY.md>
        #[arg(long)]
        no_telemetry: bool,

        /// Ask the questions in the terminal instead, with `mirrord up init`.
        #[arg(long, conflicts_with_all = ["port", "no_browser", "config_file"])]
        tui: bool,

        #[clap(flatten)]
        args: UiCommonArgs,
    },

    /// Manage per-session chaos rules for local chaos testing.
    Chaos(ChaosArgs),

    /// List the HTTP requests that a local session received, and send them to your application
    /// again.
    Replay(Box<ReplayArgs>),

    /// Manage local mirrord sessions.
    #[command(visible_alias = "sessions")]
    Session(Box<SessionArgs>),

    /// Kill a local mirrord session.
    Kill(Box<KillArgs>),

    /// Detached guardian that monitors a PID and cleans up resources when it exits.
    /// Spawned by `exec` for resources (e.g. local Redis) that must be cleaned up
    /// even after `execve` replaces the process or the CLI is interrupted.
    #[cfg(unix)]
    #[command(hide = true, name = "cleanup-guardian")]
    CleanupGuardian {
        /// PID to monitor. Cleanup runs when this PID exits.
        #[arg(long)]
        watch_pid: u32,

        /// Container runtime command (e.g. "docker", "podman") for container cleanup.
        #[arg(long)]
        container_runtime: Option<String>,

        /// Container name to remove.
        #[arg(long)]
        container_name: Option<String>,

        /// PID of a process to kill during cleanup.
        #[arg(long)]
        process_pid: Option<u32>,
    },

    /// Print mirrord config JSON schema to stdout.
    ///
    /// Used by IDE plugins. IDEs can use the schema to improve config editing experience.
    #[command(hide = true)]
    PrintSchema,
}

impl Commands {
    /// Whether the command spans every namespace (`-A`).
    pub(super) fn all_namespaces(&self) -> bool {
        match self {
            Self::DbBranches(args) => args.all_namespaces,
            Self::Queues(args) => matches!(
                args.command,
                QueuesCommand::Status {
                    all_namespaces: true,
                    ..
                }
            ),
            Self::Preview(args) => match &args.command {
                PreviewCommand::Status(args) => args.all_namespaces,
                PreviewCommand::Stop(args) => args.all_namespaces,
                PreviewCommand::Down | PreviewCommand::Wake(_) => true,
                PreviewCommand::Logs(args) => args.all_namespaces,
                PreviewCommand::Start(_)
                | PreviewCommand::Up(_)
                | PreviewCommand::Sync(_)
                | PreviewCommand::Diff(_) => false,
            },
            Self::Session(args) => args.common.all_namespaces,
            Self::Kill(args) => args.common.all_namespaces,
            Self::Subscribe(args) => args.all_namespaces,
            _ => false,
        }
    }
}

#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, ValueEnum, Debug)]
pub enum FsMode {
    /// Read & Write from remote, apart from overrides (hardcoded and configured in file)
    Write,
    /// Read from remote, Write local, apart from overrides (hardcoded and configured in file) -
    /// default
    Read,
    /// Read & Write from local (disabled)
    Local,
    /// Read & Write from local, apart from overrides (hardcoded and configured in file)
    LocalWithOverrides,
}

impl core::fmt::Display for FsMode {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            FsMode::Local => "local",
            FsMode::LocalWithOverrides => "localwithoverrides",
            FsMode::Read => "read",
            FsMode::Write => "write",
        })
    }
}

/// Parameters to override any values from mirrord-config as part of `exec` or `container` commands.
#[derive(Args, Debug)]
pub(super) struct ExecParams {
    /// Parameters for the target
    #[clap(flatten)]
    pub target: TargetParams,

    /// Parameters for the agent.
    #[clap(flatten)]
    pub agent: AgentParams,

    /// Default file system behavior: read, write, local
    #[arg(long)]
    pub fs_mode: Option<FsMode>,

    /// The env vars to filter out
    #[arg(short = 'x', long)]
    pub override_env_vars_exclude: Option<String>,

    /// The env vars to select. Default is '*'
    #[arg(short = 's', long)]
    pub override_env_vars_include: Option<String>,

    /// Disables resolving a remote DNS.
    #[arg(long)]
    pub no_remote_dns: bool,

    /// mirrord will not load into these processes, they will run completely locally.
    #[arg(long)]
    pub skip_processes: Option<String>,

    /// Accept/reject invalid certificates.
    #[arg(short = 'c', long, default_missing_value="true", num_args=0..=1, require_equals=true)]
    pub accept_invalid_certificates: Option<bool>,

    /// Steal TCP instead of mirroring
    #[arg(long = "steal")]
    pub tcp_steal: bool,

    /// Disable tcp/udp outgoing traffic
    #[arg(long)]
    pub no_outgoing: bool,

    /// Disable tcp outgoing feature.
    #[arg(long)]
    pub no_tcp_outgoing: bool,

    /// Disable udp outgoing feature.
    #[arg(long)]
    pub no_udp_outgoing: bool,

    /// Disable telemetry. See <https://github.com/metalbear-co/mirrord/blob/main/TELEMETRY.md>
    #[arg(long)]
    pub no_telemetry: bool,

    /// Disable version check on startup.
    #[arg(long)]
    pub disable_version_check: bool,

    /// Load config from config file
    /// When using -f flag without a value, defaults to "./.mirrord/mirrord.json"
    #[arg(short = 'f', long, value_hint = ValueHint::FilePath, default_missing_value = "./.mirrord/mirrord.json", num_args = 0..=1)]
    pub config_file: Option<PathBuf>,

    /// Kube context to use from Kubeconfig
    #[arg(long)]
    pub context: Option<String>,

    /// Path to env file that should be used for the execution.
    ///
    /// Allows for passing environment variables from an env file.
    ///
    /// These variables will override environment fetched from the remote target.
    #[arg(long, value_hint = ValueHint::FilePath)]
    pub env_file: Option<PathBuf>,

    /// An identifier for this mirrord session.
    ///
    /// Available as the `{{ key }}` template variable in config files.
    /// Can also be set with the `MIRRORD_KEY` environment variable.
    /// If not provided here, through `MIRRORD_KEY`, or in the config file, a unique key is
    /// generated automatically.
    #[arg(short = 'k', long)]
    pub key: Option<String>,
}

impl ExecParams {
    /// Returns these parameters as an environment variables map.
    ///
    /// The map can be used when resolving the config with [`LayerConfig::resolve`].
    pub fn as_env_vars(&self) -> HashMap<&'static OsStr, Cow<'_, OsStr>> {
        let mut envs = self.agent.as_env_vars();

        envs.extend(
            self.target
                .as_env_vars()
                .into_iter()
                .map(|(key, value)| (key, Cow::Borrowed(value))),
        );

        if self.no_telemetry {
            envs.insert(
                "MIRRORD_TELEMETRY".as_ref(),
                Cow::Borrowed("false".as_ref()),
            );
        }
        if let Some(skip_processes) = &self.skip_processes {
            envs.insert(
                "MIRRORD_SKIP_PROCESSES".as_ref(),
                Cow::Borrowed(skip_processes.as_ref()),
            );
        }
        if let Some(fs_mode) = self.fs_mode {
            #[cfg(not(target_os = "windows"))]
            let file_mode = OsString::from_vec(fs_mode.to_string().into_bytes());
            #[cfg(target_os = "windows")]
            let file_mode = OsString::from(fs_mode.to_string());
            envs.insert("MIRRORD_FILE_MODE".as_ref(), Cow::Owned(file_mode));
        }
        if let Some(override_env_vars_exclude) = &self.override_env_vars_exclude {
            envs.insert(
                MIRRORD_OVERRIDE_ENV_VARS_EXCLUDE_ENV.as_ref(),
                Cow::Borrowed(override_env_vars_exclude.as_ref()),
            );
        }
        if let Some(override_env_vars_include) = &self.override_env_vars_include {
            envs.insert(
                MIRRORD_OVERRIDE_ENV_VARS_INCLUDE_ENV.as_ref(),
                Cow::Borrowed(override_env_vars_include.as_ref()),
            );
        }
        if self.no_remote_dns {
            envs.insert(
                "MIRRORD_REMOTE_DNS".as_ref(),
                Cow::Borrowed("false".as_ref()),
            );
        }
        if let Some(accept_invalid_certificates) = self.accept_invalid_certificates {
            let value = if accept_invalid_certificates {
                tracing::warn!("Accepting invalid certificates");
                "true"
            } else {
                "false"
            };

            envs.insert(
                "MIRRORD_ACCEPT_INVALID_CERTIFICATES".as_ref(),
                Cow::Borrowed(value.as_ref()),
            );
        }
        if self.tcp_steal {
            envs.insert(
                "MIRRORD_AGENT_TCP_STEAL_TRAFFIC".as_ref(),
                Cow::Borrowed("true".as_ref()),
            );
        }
        if self.no_outgoing || self.no_tcp_outgoing {
            envs.insert(
                "MIRRORD_TCP_OUTGOING".as_ref(),
                Cow::Borrowed("false".as_ref()),
            );
        }
        if self.no_outgoing || self.no_udp_outgoing {
            envs.insert(
                "MIRRORD_UDP_OUTGOING".as_ref(),
                Cow::Borrowed("false".as_ref()),
            );
        }
        if let Some(context) = &self.context {
            envs.insert(
                "MIRRORD_KUBE_CONTEXT".as_ref(),
                Cow::Borrowed(context.as_ref()),
            );
        }
        if let Some(config_file) = &self.config_file {
            envs.insert(
                LayerConfig::FILE_PATH_ENV.as_ref(),
                Cow::Borrowed(config_file.as_ref()),
            );
        }
        if let Some(env_file) = &self.env_file {
            envs.insert(
                MIRRORD_OVERRIDE_ENV_FILE_ENV.as_ref(),
                Cow::Borrowed(env_file.as_ref()),
            );
        }
        if let Some(key) = &self.key {
            envs.insert(
                env_key::MIRRORD_ENV_KEY.as_ref(),
                Cow::Borrowed(key.as_ref()),
            );
        }

        envs
    }
}

// `mirrord exec` command
#[derive(Args, Debug)]
pub(super) struct ExecArgs {
    /// Print a temporary link that reaches this session (Team or Enterprise).
    #[arg(long)]
    pub share: bool,

    /// Windows DLL injection method.
    ///
    /// When the flag is absent, falls back to the `MIRRORD_INJECTION_METHOD` environment
    /// variable, then to `load-library`. The env fallback lets setups that cannot change
    /// the CLI invocation (launchers, IDEs) still select the method.
    #[cfg(windows)]
    #[arg(
        long,
        hide = true,
        env = MIRRORD_INJECTION_METHOD_ENV,
        default_value = "load-library",
        value_parser = InjectionMethod::parse
    )]
    pub injection_method: InjectionMethod,

    #[clap(flatten)]
    pub params: Box<ExecParams>,

    /// Binary to execute and connect with the remote pod.
    pub binary: String,

    /// Arguments to pass to the binary.
    pub(super) binary_args: Vec<String>,
}

// `mirrord dump` command
#[derive(Args, Debug)]
pub(super) struct DumpArgs {
    #[clap(flatten)]
    pub params: Box<ExecParams>,

    /// List of ports to dump data from.
    /// Can be specified multiple times.
    #[arg(short = 'p', long)]
    pub ports: Vec<u16>,
}

/// Target-related parameters, present in more than one command.
#[derive(Args, Debug)]
pub(super) struct TargetParams {
    /// Name of the target to mirror.
    ///
    /// Valid formats:
    /// - `targetless`
    /// - `pod/{pod-name}[/container/{container-name}]`
    /// - `deployment/{deployment-name}[/container/{container-name}]`
    /// - `rollout/{rollout-name}[/container/{container-name}]`
    /// - `job/{job-name}[/container/{container-name}]`
    /// - `cronjob/{cronjob-name}[/container/{container-name}]`
    /// - `statefulset/{statefulset-name}[/container/{container-name}]`
    /// - `service/{service-name}[/container/{container-name}]`
    /// - `replicaset/{replicaset-name}[/container/{container-name}]`
    /// - `label/{key}={value}[,{key}={value}...][/container/{container-name}]`
    ///
    /// E.g `pod/my-pod/container/my-container`.
    #[arg(short = 't', long)]
    pub target: Option<String>,

    /// Namespace of the pod to mirror.
    ///
    /// Defaults to the user default namespace.
    #[arg(short = 'n', long)]
    pub target_namespace: Option<String>,
}

impl TargetParams {
    /// Returns these parameters as an environment variables map.
    ///
    /// The map can be used when resolving the config with [`LayerConfig::resolve`].
    pub fn as_env_vars(&self) -> HashMap<&'static OsStr, &OsStr> {
        let mut envs: HashMap<&OsStr, &OsStr> = Default::default();

        if let Some(target) = &self.target {
            envs.insert("MIRRORD_IMPERSONATED_TARGET".as_ref(), target.as_ref());
        }
        if let Some(namespace) = &self.target_namespace {
            envs.insert("MIRRORD_TARGET_NAMESPACE".as_ref(), namespace.as_ref());
        }

        envs
    }
}

/// Agent-related parameters, present in more than one command.
#[derive(Args, Debug)]
pub(super) struct AgentParams {
    /// Agent pod namespace.
    #[arg(short = 'a', long)]
    pub agent_namespace: Option<String>,

    /// Agent log level.
    #[arg(short = 'l', long)]
    pub agent_log_level: Option<String>,

    /// Agent container image.
    #[arg(short = 'i', long)]
    pub agent_image: Option<String>,

    /// TTL for the agent pod (in seconds).
    #[arg(long)]
    pub agent_ttl: Option<u16>,

    /// Timeout for agent startup (in seconds).
    #[arg(long)]
    pub agent_startup_timeout: Option<u16>,

    /// Spawn the agent in an ephemeral container.
    #[arg(short, long)]
    pub ephemeral_container: bool,
}

impl AgentParams {
    /// Returns these parameters as an environment variables map.
    ///
    /// The map can be used when resolving the config with [`LayerConfig::resolve`].
    pub fn as_env_vars(&self) -> HashMap<&'static OsStr, Cow<'_, OsStr>> {
        let mut envs: HashMap<&'static OsStr, Cow<'_, OsStr>> = Default::default();

        if let Some(namespace) = &self.agent_namespace {
            envs.insert(
                "MIRRORD_AGENT_NAMESPACE".as_ref(),
                Cow::Borrowed(namespace.as_ref()),
            );
        }
        if let Some(log_level) = &self.agent_log_level {
            envs.insert(
                "MIRRORD_AGENT_RUST_LOG".as_ref(),
                Cow::Borrowed(log_level.as_ref()),
            );
        }
        if let Some(image) = &self.agent_image {
            envs.insert(
                "MIRRORD_AGENT_IMAGE".as_ref(),
                Cow::Borrowed(image.as_ref()),
            );
        }
        if let Some(agent_ttl) = &self.agent_ttl {
            #[cfg(not(target_os = "windows"))]
            let agent_ttl = OsString::from_vec(agent_ttl.to_string().into_bytes());
            #[cfg(target_os = "windows")]
            let agent_ttl = OsString::from(agent_ttl.to_string());
            envs.insert("MIRRORD_AGENT_TTL".as_ref(), Cow::Owned(agent_ttl));
        }
        if let Some(agent_startup_timeout) = &self.agent_startup_timeout {
            #[cfg(not(target_os = "windows"))]
            let agent_startup_timeout =
                OsString::from_vec(agent_startup_timeout.to_string().into_bytes());
            #[cfg(target_os = "windows")]
            let agent_startup_timeout = OsString::from(agent_startup_timeout.to_string());
            envs.insert(
                "MIRRORD_AGENT_STARTUP_TIMEOUT".as_ref(),
                Cow::Owned(agent_startup_timeout),
            );
        }
        if self.ephemeral_container {
            envs.insert(
                "MIRRORD_EPHEMERAL_CONTAINER".as_ref(),
                Cow::Borrowed("true".as_ref()),
            );
        }

        envs
    }
}

#[derive(Args, Debug)]
#[command(group(ArgGroup::new("port-forward").args(["port_mapping", "reverse_port_mapping"]).required(true)))]
pub(super) struct PortForwardArgs {
    /// Parameters for the target.
    #[clap(flatten)]
    pub target: TargetParams,

    /// Parameters for the agent.
    #[clap(flatten)]
    pub agent: AgentParams,

    /// Whether to accept/reject invalid certificates when connecting to the Kubernetes cluster.
    #[arg(short = 'c', long, default_missing_value="true", num_args=0..=1, require_equals=true)]
    pub accept_invalid_certificates: Option<bool>,

    /// Disable telemetry - see <https://github.com/metalbear-co/mirrord/blob/main/TELEMETRY.md>.
    #[arg(long)]
    pub no_telemetry: bool,

    /// Disable version check on startup.
    #[arg(long)]
    pub disable_version_check: bool,

    /// Load config from config file.
    ///
    /// When using this argument without a value, defaults to "./.mirrord/mirrord.json"
    #[arg(short = 'f', long, value_hint = ValueHint::FilePath, default_missing_value = "./.mirrord/mirrord.json", num_args = 0..=1)]
    pub config_file: Option<PathBuf>,

    /// Kube context to use from the Kubeconfig.
    #[arg(long)]
    pub context: Option<String>,

    /// Defines port forwarding for some local port.
    ///
    /// Expected format is: `-L [local_port:]remote_ip_or_hostname:remote_port`.
    /// If the remote is given as a hostname, it is resolved lazily,
    /// after a connection is made to the local port.
    /// Local port number defaults to be the same as the remote port number.
    ///
    /// Can be used multiple times.
    #[arg(short = 'L', long, alias = "port-mappings")]
    pub port_mapping: Vec<AddrPortMapping>,

    /// Defines reverse port forwarding for some local port.
    ///
    /// Expected format is: `-R [remote_port:]local_port`.
    /// In reverse port forwarding, traffic to the remote port on the target is stolen or
    /// mirrored to local port. Remote port number defaults to be the same as the local port
    /// number.
    ///
    /// Can be used multiple times.
    #[arg(short = 'R', long)]
    pub reverse_port_mapping: Vec<PortOnlyMapping>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AddrPortMapping {
    pub local: SocketAddr,
    pub remote: (RemoteAddr, u16),
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum RemoteAddr {
    // if the remote is given as an IPv4
    Ip(Ipv4Addr),
    // if the remote needs DNS resolution, we'll delay until PortForwarder can use the
    // AgentConnection
    Hostname(String),
}

impl FromStr for AddrPortMapping {
    type Err = PortMappingParseErr;

    fn from_str(string: &str) -> Result<Self, Self::Err> {
        fn parse_port(string: &str, original: &str) -> Result<u16, PortMappingParseErr> {
            match string.parse::<u16>() {
                Ok(0) => Err(PortMappingParseErr::PortZeroInvalid(string.to_owned())),
                Ok(port) => Ok(port),
                Err(_error) => Err(PortMappingParseErr::PortParseErr(
                    string.to_owned(),
                    original.to_owned(),
                )),
            }
        }

        fn parse_remote_addr(string: &str) -> RemoteAddr {
            string
                .parse::<Ipv4Addr>()
                .map(RemoteAddr::Ip)
                .unwrap_or(RemoteAddr::Hostname(string.to_owned()))
        }

        // expected format = local_port:dest_server:remote_port
        // alternatively,  = dest_server:remote_port
        let vec: Vec<&str> = string.split(':').collect();
        let (local_port, remote_ip_str, remote_port) = match vec.as_slice() {
            [local_port, remote_ip_str, remote_port] => {
                let local_port = parse_port(local_port, string)?;
                let remote_port = parse_port(remote_port, string)?;
                (local_port, remote_ip_str, remote_port)
            }
            [remote_ip_str, remote_port] => {
                let remote_port = parse_port(remote_port, string)?;
                (remote_port, remote_ip_str, remote_port)
            }
            _ => {
                return Err(PortMappingParseErr::InvalidFormat(string.to_owned()));
            }
        };
        let remote_addr = parse_remote_addr(remote_ip_str);

        Ok(Self {
            local: SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), local_port),
            remote: (remote_addr, remote_port),
        })
    }
}

#[derive(Error, Debug, PartialEq)]
pub enum PortMappingParseErr {
    #[error(
        "Invalid format of argument `{0}`, expected `[local-port:]remote-ipv4-or-hostname:remote-port`"
    )]
    InvalidFormat(String),

    #[error("Failed to parse port `{0}` in argument `{1}`")]
    PortParseErr(String, String),

    #[error("Port `0` is not allowed in argument `{0}`")]
    PortZeroInvalid(String),
}

#[derive(Clone, Debug, PartialEq, Copy)]
pub struct PortOnlyMapping {
    pub local: LocalPort,
    pub remote: RemotePort,
}

pub type LocalPort = u16;
pub type RemotePort = u16;

impl FromStr for PortOnlyMapping {
    type Err = PortMappingParseErr;

    fn from_str(string: &str) -> Result<Self, Self::Err> {
        fn parse_port(string: &str, original: &str) -> Result<u16, PortMappingParseErr> {
            match string.parse::<u16>() {
                Ok(0) => Err(PortMappingParseErr::PortZeroInvalid(string.to_owned())),
                Ok(port) => Ok(port),
                Err(_error) => Err(PortMappingParseErr::PortParseErr(
                    string.to_owned(),
                    original.to_owned(),
                )),
            }
        }
        // expected format = remote_port:local_port
        // alternatively,  = remote_port
        let vec: Vec<&str> = string.split(':').collect();
        let (remote, local) = match vec.as_slice() {
            [remote_port, local_port] => {
                let local_port = parse_port(local_port, string)?;
                let remote_port = parse_port(remote_port, string)?;
                (remote_port, local_port)
            }
            [remote_port] => {
                let remote_port = parse_port(remote_port, string)?;
                (remote_port, remote_port)
            }
            _ => {
                return Err(PortMappingParseErr::InvalidFormat(string.to_owned()));
            }
        };
        Ok(Self { local, remote })
    }
}

#[derive(Args, Debug)]
pub(super) struct OperatorArgs {
    #[command(subcommand)]
    pub command: OperatorCommand,
}

#[derive(Subcommand, Debug)]
pub(super) enum OperatorCommand {
    /// This will install the operator, which requires a seat based license to be used.
    ///
    /// NOTE: You don't need to install the operator to use open source mirrord features.
    // DEPRECATED: use the helm chart instead: https://github.com/metalbear-co/charts/
    #[clap(hide(true))]
    Setup,
    /// Install the mirrord operator into the cluster of the kubecontext given with `--context`, else
    /// the global config's `kube_context`, else the current kubecontext.
    ///
    /// Without `--api-key` or `--from-signup`, logs you in and creates your organization's
    /// operator API key, then installs the helm chart's default values (use the chart directly for
    /// anything custom).
    Install(Box<OperatorInstallArgs>),
    /// Start a 7-day mirrord Enterprise trial under a new organization, for AI agents.
    ///
    /// Saves the trial's API key on this machine for `mirrord operator install --from-signup`.
    Signup(OperatorSignupArgs),
    /// Remove the mirrord operator that `mirrord operator install` installed from the cluster of
    /// the kubecontext given with `--context`, else the global config's `kube_context`, else the
    /// current kubecontext.
    ///
    /// Also removes what a failed `mirrord operator install` left behind.
    Uninstall(OperatorUninstallArgs),
    /// Print operator status
    Status {
        /// Specify config file to use
        #[arg(short = 'f', long, value_hint = ValueHint::FilePath, default_missing_value = "./.mirrord/mirrord.json", num_args = 0..=1)]
        config_file: Option<PathBuf>,
    },
    /// Operator session management commands.
    ///
    /// Allows the user to forcefully kill living sessions.
    Session {
        #[command(subcommand)]
        command: SessionCommand,
        /// Load config from config file.
        /// When using -f flag without a value, defaults to "./.mirrord/mirrord.json"
        #[arg(short = 'f', long, value_hint = ValueHint::FilePath, default_missing_value = "./.mirrord/mirrord.json", num_args = 0..=1, global = true)]
        config_file: Option<PathBuf>,
    },
}

#[derive(Args, Debug)]
pub(super) struct OperatorInstallArgs {
    /// Operator API key, the same key the helm chart takes as `cloud.apiKey.key`.
    ///
    /// Without it or `--from-signup`, the command logs you in to the MetalBear app (like
    /// `mirrord login`) and creates the operator API key of your organization, which goes into the
    /// cluster without being shown.
    #[arg(long, env = "MIRRORD_OPERATOR_API_KEY", hide_env_values = true)]
    pub api_key: Option<String>,

    /// Install with the API key of the trial that `mirrord operator signup` started on this
    /// machine.
    #[arg(long, conflicts_with_all = ["api_key", "cluster_hint", "no_hint"])]
    pub from_signup: bool,

    /// Has no effect. Kept so that scripts written for earlier versions keep working.
    #[arg(long, hide = true)]
    pub no_browser: bool,

    /// Name of the operator API key the command creates, shown in your organization's settings.
    ///
    /// Defaults to the cluster's ID, the UID of its `default` namespace.
    #[arg(long, conflicts_with_all = ["api_key", "no_hint"])]
    pub cluster_hint: Option<String>,

    /// Do not name the operator API key after the cluster.
    #[arg(long, conflicts_with = "api_key")]
    pub no_hint: bool,

    /// Kube context to install the operator into, instead of the global or current one.
    #[arg(long)]
    pub context: Option<String>,

    /// Install without asking for confirmation. Without a terminal, the command never asks.
    #[arg(short, long)]
    pub yes: bool,

    /// Install from a local rendered chart manifest instead of the latest published one.
    #[arg(long, env = "MIRRORD_OPERATOR_INSTALL_MANIFEST", hide = true)]
    pub manifest: Option<PathBuf>,

    /// Base URL of the MetalBear app, used to log in and create the operator API key.
    #[arg(
        long,
        env = "MIRRORD_OPERATOR_INSTALL_APP_URL",
        hide = true,
        default_value = "https://app.metalbear.com"
    )]
    pub app_url: Url,

    /// How long to wait for the operator to become ready before the installation fails.
    ///
    /// Lets the e2e tests fail an installation without waiting for the default.
    #[arg(
        long,
        env = "MIRRORD_OPERATOR_INSTALL_READY_TIMEOUT",
        hide = true,
        value_parser = humantime::parse_duration,
        default_value = "5m"
    )]
    pub ready_timeout: Duration,
}

#[derive(Args, Debug)]
pub(super) struct OperatorSignupArgs {
    /// Name shown on the claim page to identify the cluster, by default its `default` namespace
    /// UID.
    #[arg(long, conflicts_with = "no_hint")]
    pub cluster_hint: Option<String>,

    /// Do not send a cluster hint to the claim page.
    #[arg(long)]
    pub no_hint: bool,

    /// Kube context whose cluster the hint names, instead of the current one.
    #[arg(long)]
    pub context: Option<String>,

    /// Base URL of the MetalBear app, used for the signup.
    #[arg(
        long,
        env = "MIRRORD_OPERATOR_INSTALL_APP_URL",
        hide = true,
        default_value = "https://app.metalbear.com"
    )]
    pub app_url: Url,
}

#[derive(Args, Debug)]
pub(super) struct OperatorUninstallArgs {
    /// Kube context to remove the operator from, instead of the global or current one.
    #[arg(long)]
    pub context: Option<String>,

    /// Remove without asking for confirmation. Without a terminal, the command never asks.
    #[arg(short, long)]
    pub yes: bool,

    /// Remove the objects of a local rendered chart manifest instead of the published one.
    #[arg(long, env = "MIRRORD_OPERATOR_INSTALL_MANIFEST", hide = true)]
    pub manifest: Option<PathBuf>,
}

/// `mirrord operator session` family of commands.
///
/// Allows the user to forcefully kill operator sessions, use with care!
///
/// Implements [`core::fmt::Display`] to show the user a nice message. Session ids are rendered as
/// uppercase hex there, matching both the `Session ID` column of `mirrord operator status` and the
/// form [`hex_id`] accepts, so the id echoed back is the one the user typed.
#[derive(Debug, Subcommand, Clone, Copy)]
pub(crate) enum SessionCommand {
    /// Stops one or all operator sessions.
    #[command(alias = "kill")]
    Stop {
        /// Id of the session.
        #[arg(short, long, value_parser = hex_id, required_unless_present = "all")]
        id: Option<u64>,

        /// Stop all operator sessions.
        #[arg(long, conflicts_with = "id")]
        all: bool,
    },
    /// Compatibility command for stopping all operator sessions.
    #[command(hide = true, name = "kill-all")]
    KillAll,

    /// Kills _inactive_ sessions, might be useful if an undead session is still being stored in
    /// the session storage.
    #[clap(hide(true))]
    RetainActive,
}

impl core::fmt::Display for SessionCommand {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            SessionCommand::Stop { id: Some(id), .. } => {
                write!(f, "mirrord operator session stop --id {id:X}")
            }
            SessionCommand::Stop { id: None, .. } | SessionCommand::KillAll => {
                write!(f, "mirrord operator session stop --all")
            }
            SessionCommand::RetainActive => write!(f, "mirrord operator retain-active"),
        }
    }
}

/// Parses the operator session id from hex (without `0x` prefix) into `u64`.
///
/// Older operators report a multi-cluster session's id as the name it is stored under, which is the
/// id behind an `mc-` or `mc-copy-` prefix. Both forms are taken, so an id read off `mirrord
/// operator status` addresses the session whichever of the two the operator reports. Hex digits
/// never spell the prefix, so a bare id can never be mistaken for a stored name.
pub(crate) fn hex_id(raw: &str) -> Result<u64, String> {
    let id = raw
        .strip_prefix("mc-copy-")
        .or_else(|| raw.strip_prefix("mc-"))
        .unwrap_or(raw);

    u64::from_str_radix(id, 16)
        .map_err(|fail| format!("Failed parsing hex session id value with {fail}!"))
}

#[derive(ValueEnum, Clone, Debug)]
pub enum Format {
    Json,
}

#[derive(Args, Debug)]
pub(super) struct ListTargetArgs {
    /// Specify the format of the output.
    #[arg(
        short = 'o',
        long = "output",
        value_name = "FORMAT",
        value_enum,
        default_value_t = Format::Json
    )]
    pub output: Format,

    /// Specify the namespace to list targets in.
    #[arg(short = 'n', long = "namespace")]
    pub namespace: Option<String>,

    /// Specify config file to use.
    #[arg(short = 'f', long, value_hint = ValueHint::FilePath)]
    pub config_file: Option<PathBuf>,

    /// Specify the type of target to be retrieved. If `None`, all types are retrieved.
    /// Can be used multiple times to specify multiple target types.
    #[arg(short = 't', long)]
    pub target_type: Option<Vec<TargetType>>,
}

impl ListTargetArgs {
    /// Controls the output of `mirrord ls`.
    /// If set to `true`, the command outputs a JSON object that contains more data.
    /// Otherwise, it outputs a plain array of target paths.
    pub(super) const RICH_OUTPUT_ENV: &str = "MIRRORD_LS_RICH_OUTPUT";
}

#[derive(Args, Debug)]
pub(super) struct ExtensionExecArgs {
    /// Specify config file to use
    #[arg(short = 'f', long, value_hint = ValueHint::FilePath, default_missing_value = "./mirrord.json", num_args = 0..=1)]
    pub config_file: Option<PathBuf>,
    /// Specify target
    #[arg(short = 't')]
    pub target: Option<String>,
    /// User executable - the executable the layer is going to be injected to.
    #[arg(short = 'e')]
    pub executable: Option<String>,
}

/// Args for the [`mod@super::verify_config`] mirrord-cli command.
#[derive(Args, Debug)]
#[command(group(ArgGroup::new("verify-config")))]
pub(super) struct VerifyConfigArgs {
    /// Verify config from IDE extensions.
    #[arg(long, hide = true)]
    pub(super) ide: bool,

    /// Config file path.
    pub(super) path: PathBuf,

    /// Display a fully resolved config with all default values.
    #[arg(long)]
    pub(super) resolved: bool,
}

#[derive(Args, Debug)]
pub(super) struct CompletionsArgs {
    pub(super) shell: Shell,
}

#[derive(Args, Debug)]
pub(super) struct DiagnoseArgs {
    #[command(subcommand)]
    pub command: DiagnoseCommand,
}

#[derive(Subcommand, Debug)]
/// Commands for diagnosing potential issues introduced by mirrord.
pub(super) enum DiagnoseCommand {
    /// Check network connectivity and provide RTT (latency) statistics.
    Latency {
        /// Specify config file to use
        #[arg(short = 'f', long, value_hint = ValueHint::FilePath, default_missing_value = "./.mirrord/mirrord.json", num_args = 0..=1)]
        config_file: Option<PathBuf>,
    },
    /// Print the user fingerprints from the local credentials file.
    ///
    /// The fingerprint is what the operator uses to identify individual users (e.g. for seat
    /// counting). One fingerprint is shown per operator license the machine has connected to.
    License,
    /// Show where a session's time went: its start, and the calls mirrord answered for the
    /// application.
    ///
    /// "Session start" is what the operator did before your application could start, phase by
    /// phase. It is there for sessions that use an operator which records it.
    ///
    /// "Application calls" is what your application then waited on mirrord for. mirrord counts
    /// every call it does not leave to your machine: name lookups, file operations (open, read,
    /// write, stat and the like), outgoing connections, port subscriptions and the fetch of the
    /// remote environment. Those go through mirrord to the cluster, except a read that mirrord
    /// answers from data it already fetched, which is counted too and shows as a fast call. It
    /// prints how many there were of each kind, the total wait, the slowest one, and what the
    /// slowest single calls were for. Calls mirrord leaves to your machine are not counted, and
    /// neither is your application's own code.
    ///
    /// The calls are counted where mirrord intercepts them, so the language of the application
    /// does not matter. Go programs are covered too: on Linux through the hooks on the Go
    /// runtime's own system calls, on macOS through the system library Go uses there.
    ///
    /// Everything shown about the application comes from a file on this machine, and stays on
    /// it.
    Timings {
        /// Show this session instead of the latest one of this machine. The id is what `mirrord
        /// exec` prints as "session ID".
        #[arg(long)]
        session: Option<String>,
        /// Config file to use for reaching the operator. Without it the session's own cluster
        /// is asked.
        #[arg(short = 'f', long, value_hint = ValueHint::FilePath, default_missing_value = "./.mirrord/mirrord.json", num_args = 0..=1)]
        config_file: Option<PathBuf>,
        /// Print one JSON object with a key per section.
        #[arg(long)]
        json: bool,
    },
    /// Send the stored report for protected macOS binaries that required Rosetta.
    #[cfg(target_os = "macos")]
    SipReport,
}

// `mirrord container` command
#[derive(Args, Debug)]
#[clap(args_conflicts_with_subcommands = true)]
pub(super) struct ContainerArgs {
    /// Parameters to be passed to mirrord.
    #[clap(flatten)]
    pub params: Box<ExecParams>,

    /// Container command to be executed
    #[arg(trailing_var_arg = true)]
    pub exec: Vec<String>,
}

impl ContainerArgs {
    /// Unpack exec command to inner components [`RuntimeArgs`] and [`ExecParams`]
    /// (need to parse [`RuntimeArgs`] here just to make clap happy with nested trailing_var_arg)
    pub fn into_parts(self) -> (RuntimeArgs, ExecParams) {
        let ContainerArgs { params, exec } = self;

        let runtime_args = RuntimeArgs::parse_from(
            std::iter::once("mirrord container exec --".into()).chain(exec),
        );

        (runtime_args, *params)
    }
}

#[derive(Args, Debug)]
pub struct ExtensionContainerArgs {
    /// Specify config file to use
    #[arg(short = 'f', long, value_hint = ValueHint::FilePath)]
    pub config_file: Option<PathBuf>,

    /// Specify target
    #[arg(short = 't')]
    pub target: Option<String>,
}

#[derive(Parser, Debug)]
pub struct RuntimeArgs {
    /// Which kind of container runtime to use.
    #[arg(value_enum)]
    pub runtime: ContainerRuntime,

    #[command(subcommand)]
    /// Command to use with `mirrord container`.
    pub command: ContainerRuntimeCommand,
}

/// Supported command for using mirrord with container runtimes.
#[derive(Subcommand, Debug, Clone)]
pub(super) enum ContainerRuntimeCommand {
    /// Execute a `<RUNTIME> create` command with mirrord loaded. (not supported with )
    #[command(hide = true)]
    Create {
        /// Arguments that will be propogated to underlying `<RUNTIME> create` command.
        #[arg(allow_hyphen_values = true, trailing_var_arg = true)]
        runtime_args: Vec<String>,
    },
    /// Execute a `<RUNTIME> run` command with mirrord loaded.
    Run {
        /// Arguments that will be propogated to underlying `<RUNTIME> run` command.
        #[arg(allow_hyphen_values = true, trailing_var_arg = true)]
        runtime_args: Vec<String>,
    },
}

impl ContainerRuntimeCommand {
    pub fn create<T: Into<String>>(runtime_args: impl IntoIterator<Item = T>) -> Self {
        ContainerRuntimeCommand::Create {
            runtime_args: runtime_args.into_iter().map(T::into).collect(),
        }
    }

    pub fn has_publish(&self) -> bool {
        let runtime_args = match self {
            ContainerRuntimeCommand::Run { runtime_args } => runtime_args,
            _ => return false,
        };

        let mut hit_trailing_token = false;

        runtime_args.iter().any(|runtime_arg| {
            hit_trailing_token = hit_trailing_token || runtime_arg == "--";

            !hit_trailing_token && matches!(runtime_arg.as_str(), "-p" | "--publish")
        })
    }

    pub fn into_parts(self) -> (Vec<String>, Vec<String>) {
        match self {
            ContainerRuntimeCommand::Create { runtime_args } => {
                (vec!["create".to_owned()], runtime_args)
            }
            ContainerRuntimeCommand::Run { runtime_args } => (vec!["run".to_owned()], runtime_args),
        }
    }
}

#[derive(Args, Debug)]
pub(super) struct VpnArgs {
    /// Specify the Kubernetes namespace to vpn into.
    #[arg(short = 'n', long)]
    pub namespace: Option<String>,

    /// Load config from config file
    /// When using -f flag without a value, defaults to "./.mirrord/mirrord.json"
    #[arg(short = 'f', long, value_hint = ValueHint::FilePath, default_missing_value = "./.mirrord/mirrord.json", num_args = 0..=1)]
    pub config_file: Option<PathBuf>,

    #[cfg(target_os = "macos")]
    /// Path to resolver (macOS)
    #[arg(long, default_value = "/etc/resolver")]
    pub resolver_path: PathBuf,
}

#[derive(Args, Debug)]
pub(super) struct DbBranchesArgs {
    /// Specify the namespace to operate on
    #[arg(short = 'n', long = "namespace", global = true)]
    pub namespace: Option<String>,

    /// Operate on all namespaces
    #[arg(
        short = 'A',
        long = "all-namespaces",
        conflicts_with = "namespace",
        global = true
    )]
    pub all_namespaces: bool,

    /// Load config from config file
    /// When using -f flag without a value, defaults to "./.mirrord/mirrord.json"
    #[arg(short = 'f', long, value_hint = ValueHint::FilePath, default_missing_value = "./.mirrord/mirrord.json", num_args = 0..=1, global = true)]
    pub config_file: Option<PathBuf>,

    #[command(subcommand)]
    pub command: DbBranchesCommand,
}

#[derive(Subcommand, Debug)]
pub(super) enum DbBranchesCommand {
    /// Show the status of database branches
    Status {
        /// Names of specific branches to show status for (all branches if none specified)
        #[arg()]
        names: Vec<String>,
    },
    /// Show active portforward connections for database branches
    Connections {
        /// Format output for terminal display or scripting.
        #[arg(long, default_value_t)]
        format: DbBranchesConnectionsFormat,
    },
    /// Stop database branches.
    #[command(alias = "destroy")]
    Stop {
        /// Stop all branches.
        #[arg(long, conflicts_with = "names")]
        all: bool,
        /// Names of specific branches to stop.
        #[arg(required_unless_present = "all")]
        names: Vec<String>,
    },
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, ValueEnum, Display)]
#[strum(serialize_all = "lowercase")]
pub(super) enum DbBranchesConnectionsFormat {
    #[default]
    Pretty,
    Json,
}

#[derive(Args, Debug)]
pub(super) struct LambdaArgs {
    #[command(subcommand)]
    pub command: LambdaCommand,
}

#[derive(Subcommand, Debug)]
pub(super) enum LambdaCommand {
    /// Run a Lambda runtime interface client against the invocations that a session steals from a
    /// Lambda function.
    ///
    /// `mirrord exec` runs the command under it by itself when the target is a Lambda function with
    /// the mirrord layer. It listens on the invocation port, serves the Lambda Runtime API to the
    /// command at `AWS_LAMBDA_RUNTIME_API`, and exits with the command's status.
    Runtime(LambdaRuntimeArgs),
}

#[derive(Args, Debug)]
pub(crate) struct LambdaRuntimeArgs {
    /// Port the layer delivers invocations to, which the session steals.
    #[arg(long, default_value = "8080")]
    pub invocation_port: NonZeroU16,

    /// The runtime interface client to run, with its arguments.
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        required = true,
        num_args = 1..
    )]
    pub command: Vec<OsString>,
}

#[derive(Args, Debug)]
pub(super) struct QueuesArgs {
    /// Load config from config file
    /// When using -f flag without a value, defaults to "./.mirrord/mirrord.json"
    #[arg(short = 'f', long, value_hint = ValueHint::FilePath, default_missing_value = "./.mirrord/mirrord.json", num_args = 0..=1)]
    pub config_file: Option<PathBuf>,

    #[command(subcommand)]
    pub command: QueuesCommand,
}

#[derive(Subcommand, Debug)]
pub(super) enum QueuesCommand {
    /// Show the status of active queue-splitting sessions.
    ///
    /// Without a name it lists every active session as a table. With a name it
    /// shows the full detail of that one split: its filters, the queues the
    /// operator resolved, the temporary queues created for the session, and
    /// each target pod.
    Status {
        /// Name of a single queue split to show in detail, for example
        /// `188077e775989dc7.sqs-consumer.deployment`. Omit to list all sessions.
        name: Option<String>,

        /// Namespace to query. Defaults to `target.namespace` from the mirrord
        /// config, then the kubeconfig's default namespace. Use -A to query
        /// every namespace.
        #[arg(short = 'n', long = "namespace")]
        namespace: Option<String>,

        /// Query all namespaces.
        #[arg(short = 'A', long = "all-namespaces", conflicts_with = "namespace")]
        all_namespaces: bool,

        /// Add a column with the temporary queues mirrord created for each
        /// session, for example the `mirrord-tmp-` prefixed SQS queues. Off by
        /// default because the names are long and only matter when tracing a
        /// resource in the broker back to its session.
        #[arg(long = "temp-queues")]
        temp_queues: bool,
    },
}

/// `mirrord fix` args.
#[derive(Args, Debug)]
pub struct FixArgs {
    /// Command to use with `mirrord fix`.
    #[command(subcommand)]
    pub command: FixCommand,
}

/// `mirrord fix` commands.
#[derive(Subcommand, Debug)]
pub enum FixCommand {
    /// Look for non-absolute paths in kubeconfig and interactively make them absolute.
    Kubeconfig(FixKubeconfig),
}

/// `mirrord fix kubeconfig` args
#[derive(Args, Debug)]
pub struct FixKubeconfig {
    /// Explicitly set path of the kubeconfig file
    #[arg(env = "MIRRORD_KUBECONFIG", long = "kubeconfig")]
    pub file_path: Option<PathBuf>,

    /// Do not make any actual changes, just print what would be changed
    #[arg(long = "dry-run")]
    pub dry_run: bool,
}

/// Arguments for `mirrord preview` command.
#[derive(Args, Debug)]
pub(super) struct PreviewArgs {
    /// Arguments shared across `mirrord preview` commands.
    #[command(flatten)]
    pub common: PreviewCommonArgs,

    /// Subcommand to use with `mirrord preview`.
    #[command(subcommand)]
    pub command: PreviewCommand,
}

/// Arguments for the `mirrord login` command.
#[derive(Args, Debug)]
pub(super) struct LoginArgs {
    /// URL to log in to: the operator's URL (the chart's `sso.url`, for example
    /// `https://mirrord.corp.example.com`), or mirrord Cloud.
    ///
    /// Without it, logs in to mirrord Cloud. Read from `MIRRORD_METALBEAR_CLOUD_URL` like the
    /// cloud a standalone sessions-manager trusts, so logging in with it set gets the token that
    /// sessions-manager expects.
    #[arg(
        long,
        env = "MIRRORD_METALBEAR_CLOUD_URL",
        default_value = "https://app.metalbear.com"
    )]
    pub url: Url,
}

/// Arguments for the `mirrord logout` command.
#[derive(Args, Debug)]
pub(super) struct LogoutArgs {
    /// URL to log out of: an operator's URL as passed to `mirrord login --url`, or mirrord Cloud.
    #[arg(long)]
    pub url: Url,
}

/// Arguments for the `mirrord whoami` command.
#[derive(Args, Debug)]
pub(super) struct WhoamiArgs {
    /// Print the logins as JSON instead of a table, for the IDE extensions and scripts.
    #[arg(short = 'o', long = "output", value_name = "FORMAT", value_enum)]
    pub output: Option<Format>,
}

/// Arguments for the `mirrord subscribe` command.
#[derive(Args, Debug)]
pub(super) struct SubscribeArgs {
    /// Session key to subscribe to.
    ///
    /// Matches the `--key` value passed to `mirrord exec` for the session whose interception
    /// events you want to observe. Can also be set via the `key` field in the mirrord config file.
    /// Omit it to stream the events of every session in the namespace (see `--namespace`), each
    /// naming its session (operator 3.210.0 or newer).
    #[arg(short = 'k', long)]
    pub key: Option<String>,

    /// Namespace whose events to stream. Defaults to `target.namespace` from the mirrord config,
    /// then the kubeconfig's default namespace. Use -A to stream every namespace.
    #[arg(
        short = 'n',
        long = "namespace",
        value_parser = clap::builder::NonEmptyStringValueParser::new()
    )]
    pub namespace: Option<String>,

    /// Stream the events of every namespace.
    #[arg(short = 'A', long = "all-namespaces", conflicts_with = "namespace")]
    pub all_namespaces: bool,

    /// Pretty-print each event instead of emitting compact, one-line JSON.
    #[arg(long)]
    pub pretty: bool,

    #[command(flatten)]
    pub event_stream_options: EventStreamOptions,

    /// Load config from config file.
    /// When using -f flag without a value, defaults to "./.mirrord/mirrord.json"
    #[arg(short = 'f', long, value_hint = ValueHint::FilePath, default_missing_value = "./.mirrord/mirrord.json", num_args = 0..=1)]
    pub config_file: Option<PathBuf>,

    /// Kube context to use from Kubeconfig.
    #[arg(long)]
    pub context: Option<String>,
}

impl SubscribeArgs {
    pub fn as_env_vars(&self) -> HashMap<&'static OsStr, &OsStr> {
        let mut envs = HashMap::default();

        if let Some(key) = &self.key {
            envs.insert(env_key::MIRRORD_ENV_KEY.as_ref(), key.as_ref());
        }

        if let Some(namespace) = &self.namespace {
            envs.insert("MIRRORD_TARGET_NAMESPACE".as_ref(), namespace.as_ref());
        }

        if let Some(ctx) = &self.context {
            envs.insert("MIRRORD_KUBE_CONTEXT".as_ref(), ctx.as_ref());
        }

        if let Some(cfg_file) = &self.config_file {
            envs.insert(LayerConfig::FILE_PATH_ENV.as_ref(), cfg_file.as_ref());
        }

        envs
    }
}

/// `mirrord preview` subcommands.
#[derive(Subcommand, Debug)]
pub(super) enum PreviewCommand {
    /// Start a new preview environment or update an existing one.
    Start(PreviewStartArgs),
    /// Start a preview environment for every service of a mirrord-up.yaml that has an image.
    ///
    /// Each service's image comes from `--image <service>=<image ref>`, then
    /// `MIRRORD_<SERVICE>_IMAGE`. Services without one are skipped. `sync` is ignored: `mirrord
    /// preview sync` previews the services with `sync` and syncs their local directories, and
    /// running both commands for one service under one key replaces one preview with the other.
    /// All sessions run under one key: `--key`, then `MIRRORD_KEY`, then the git branch
    /// (`GITHUB_HEAD_REF` when set), or a random key on `main`, `master` or without a branch.
    Up(PreviewUpArgs),
    /// Start a preview environment for every service of a mirrord-up.yaml with `sync` and without
    /// `skip`, and sync the service's `sync.files` directories into its preview pod.
    ///
    /// Each preview runs the service's image (`--image <service>=<image ref>`, then
    /// `MIRRORD_<SERVICE>_IMAGE`) or, without one, the target's image, with the local directories
    /// in it. An image also previews a service with `skip`. The command syncs the local code and
    /// returns when every preview is ready; with `--watch`, it then keeps syncing changes. A later
    /// run for a service without an image reuses a live session with the same settings and takes
    /// over its sync from an earlier `mirrord preview sync`, and a service with an image always
    /// gets a new session, which pulls the image again. `mirrord preview up` for the same service
    /// and key replaces the preview with one without code sync, and the other way round. The key is
    /// found as `mirrord preview up` finds it.
    Sync(PreviewSyncArgs),
    /// Show the status of preview environments.
    Status(PreviewStatusArgs),
    /// Delete preview environments.
    Stop(PreviewStopArgs),
    /// Delete every preview environment under a key, in all namespaces, like
    /// `mirrord preview stop -k <key> -A`.
    ///
    /// Finds the key the way `mirrord preview up` does: `--key`, then `MIRRORD_KEY`, then the git
    /// branch (`GITHUB_HEAD_REF` when set). On `main`, `master` or without a branch, `--key` is
    /// required. Succeeds when there is nothing to delete.
    ///
    /// Deletes them in every kube context the services of the mirrord-up.yaml run in (`-f`, or
    /// `mirrord-up.yaml` when it exists), as `mirrord preview up` picks them. Without a file, in
    /// the context of `--context`, the global config or the kubeconfig.
    Down,
    /// Wake every preview environment under a key, in all namespaces, and wait until each one's
    /// pods are ready.
    ///
    /// Finds the key and the kube contexts the way `mirrord preview down` does. A preview that is
    /// idle boots its pods, and one that already runs counts as ready. While the command runs, no
    /// preview under the key idles, and the idle countdown of each one starts over when it ends.
    /// A multi-cluster preview also wakes its replica copies on the other workload clusters.
    ///
    /// A preview that a `mirrord exec` session pauses is skipped with a warning. The command fails
    /// when a preview fails or isn't ready within `--timeout`, and succeeds when there is nothing
    /// to wake.
    Wake(PreviewWakeArgs),
    /// Print the output of preview environments' pods.
    Logs(PreviewLogsArgs),
    /// Show how the manifests passed with `--resource` differ from the live cluster.
    ///
    /// Runs the same checks as `mirrord preview start --resource` (which objects the target's
    /// pod uses, how each compares with the live one, and whether the cluster accepts the
    /// changed ones) and prints a diff per object. Creates nothing.
    Diff(PreviewDiffArgs),
}

/// Arguments shared across all `mirrord preview` subcommands.
#[derive(Args, Debug)]
pub(super) struct PreviewCommonArgs {
    /// Environment key for the preview environment.
    ///
    /// Can also be set with the `MIRRORD_KEY` environment variable or via the `key` field in the
    /// mirrord config file. `mirrord preview up`, `mirrord preview sync`, `mirrord preview down`
    /// and `mirrord preview wake` read no mirrord config: without either, their key is the git
    /// branch (`GITHUB_HEAD_REF` when set).
    #[arg(short = 'k', long, global = true)]
    pub key: Option<String>,

    /// Load config from config file.
    ///
    /// When using -f flag without a value, defaults to "./.mirrord/mirrord.json". For
    /// `mirrord preview up`, `mirrord preview sync`, `mirrord preview down` and `mirrord preview
    /// wake`, the mirrord-up.yaml to read instead, `mirrord-up.yaml` by default.
    #[arg(short = 'f', long, value_hint = ValueHint::FilePath, default_missing_value = DEFAULT_PREVIEW_CONFIG_FILE, num_args = 0..=1, global = true)]
    pub config_file: Option<PathBuf>,

    /// Kube context to use from Kubeconfig.
    #[arg(long, global = true)]
    pub context: Option<String>,
}

/// What a bare `-f` stands for in the `mirrord preview` subcommands.
pub(crate) const DEFAULT_PREVIEW_CONFIG_FILE: &str = "./.mirrord/mirrord.json";

impl PreviewCommonArgs {
    /// Convert the common CLI arguments to environment variable overrides.
    pub fn as_env_vars(&self) -> HashMap<&'static OsStr, Cow<'_, OsStr>> {
        let mut envs = HashMap::default();

        if let Some(key) = &self.key {
            envs.insert(
                env_key::MIRRORD_ENV_KEY.as_ref(),
                Cow::Borrowed(key.as_ref()),
            );
        }
        if let Some(config_file) = &self.config_file {
            envs.insert(
                LayerConfig::FILE_PATH_ENV.as_ref(),
                Cow::Borrowed(config_file.as_ref()),
            );
        }
        if let Some(context) = &self.context {
            envs.insert(
                "MIRRORD_KUBE_CONTEXT".as_ref(),
                Cow::Borrowed(context.as_ref()),
            );
        }

        envs
    }
}

/// Arguments for `mirrord preview start` command.
#[derive(Args, Debug)]
pub(super) struct PreviewStartArgs {
    /// Container image to run in the preview pod.
    ///
    /// The image must be pre-built and pushed to a registry accessible by the cluster.
    #[arg(short = 'i', long)]
    pub image: Option<String>,

    /// Target to copy configuration from.
    ///
    /// Valid formats:
    /// - `pod/{pod-name}[/container/{container-name}]`
    /// - `deployment/{deployment-name}[/container/{container-name}]`
    /// - `rollout/{rollout-name}[/container/{container-name}]`
    /// - `statefulset/{statefulset-name}[/container/{container-name}]`
    /// - `cronjob/{cronjob-name}[/container/{container-name}]`
    ///
    /// The preview pod will be a copy of the target's pod spec with your image. A cronjob
    /// target gets an isolated CronJob instead, triggered once on start and then run on the
    /// source schedule (override it with `feature.preview.cronjob.schedule`).
    #[arg(short = 't', long)]
    pub target: Option<String>,

    /// Namespace of the target.
    #[arg(short = 'n', long)]
    pub target_namespace: Option<String>,

    /// TTL in minutes for the preview session.
    ///
    /// The operator will terminate the session after this time elapses.
    ///
    /// Set to `"infinite"` to disable TTL.
    #[arg(long)]
    pub ttl: Option<PreviewTtl>,

    /// How long (in seconds) to wait for the preview to become ready.
    ///
    /// If the session hasn't reached `Ready` within this time, the CLI deletes it.
    #[arg(long)]
    pub timeout: Option<u64>,

    /// Replace an existing preview session with the same key and target.
    ///
    /// Without this flag, the CLI will refuse to create a session if one already exists
    /// for the same key+target combination.
    ///
    /// *DEPRECATED*: The behavior that this flag enabled is now the default, so using it does
    /// nothing.
    #[arg(long)]
    pub force: bool,

    #[command(flatten)]
    pub manifests: ManifestSourceArgs,
}

impl PreviewStartArgs {
    /// Convert CLI arguments to environment variable overrides for config resolution.
    pub fn as_env_vars<'a>(
        &'a self,
        common: &'a PreviewCommonArgs,
    ) -> HashMap<&'static OsStr, Cow<'a, OsStr>> {
        let mut envs = common.as_env_vars();

        if let Some(image) = &self.image {
            envs.insert(
                "MIRRORD_PREVIEW_IMAGE".as_ref(),
                Cow::Borrowed(image.as_ref()),
            );
        }
        if let Some(target) = &self.target {
            envs.insert(
                "MIRRORD_IMPERSONATED_TARGET".as_ref(),
                Cow::Borrowed(target.as_ref()),
            );
        }
        if let Some(namespace) = &self.target_namespace {
            envs.insert(
                "MIRRORD_TARGET_NAMESPACE".as_ref(),
                Cow::Borrowed(namespace.as_ref()),
            );
        }
        if let Some(ttl) = &self.ttl {
            #[cfg(not(target_os = "windows"))]
            let ttl = OsString::from_vec(ttl.to_string().into_bytes());
            #[cfg(target_os = "windows")]
            let ttl = OsString::from(ttl.to_string());
            envs.insert("MIRRORD_PREVIEW_TTL_MINS".as_ref(), Cow::Owned(ttl));
        }
        if let Some(timeout) = &self.timeout {
            #[cfg(not(target_os = "windows"))]
            let timeout = OsString::from_vec(timeout.to_string().into_bytes());
            #[cfg(target_os = "windows")]
            let timeout = OsString::from(timeout.to_string());
            envs.insert(
                "MIRRORD_PREVIEW_CREATION_TIMEOUT_SECS".as_ref(),
                Cow::Owned(timeout),
            );
        }

        envs
    }
}

/// Arguments for `mirrord preview up` command, which `mirrord preview sync` takes too.
#[derive(Args, Debug)]
pub(super) struct PreviewUpArgs {
    /// Container image for one service, as `<service>=<image ref>`, e.g.
    /// `--image api=ghcr.io/acme/api:3f9a2c1`. Repeat it once per service.
    ///
    /// Takes precedence over `MIRRORD_<SERVICE>_IMAGE`.
    #[arg(long, value_name = "SERVICE=IMAGE")]
    pub image: Vec<String>,

    /// TTL in minutes for every preview session.
    ///
    /// The operator will terminate each session after this time elapses. A session that `mirrord
    /// preview sync` reuses keeps the time it had left.
    ///
    /// Set to `"infinite"` to disable TTL.
    #[arg(long)]
    pub ttl: Option<PreviewTtl>,

    /// How long (in seconds) to wait for each preview to become ready.
    ///
    /// If a session hasn't reached `Ready` within this time, the CLI deletes it, unless `mirrord
    /// preview sync` reused the session from an earlier run. For `mirrord preview sync`, it is the
    /// longest time without progress: each new state of the session or of the preview pod, and
    /// each applied sync, starts it again, and it doesn't run while the pod copies the image's
    /// files to the code volume, while the CLI lists, packs or sends the files of a sync, while the
    /// pod applies them or while `sync.prepare` runs.
    #[arg(long)]
    pub timeout: Option<u64>,
}

/// Arguments for `mirrord preview sync` command.
#[derive(Args, Debug)]
pub(super) struct PreviewSyncArgs {
    #[command(flatten)]
    pub up: PreviewUpArgs,

    /// Keep running after the previews are up, and sync each change under the `sync` directories
    /// into the preview pods, so one run performs many syncs. A change to `.git`, or to a
    /// path that git or the entry's `ignore` leaves out, syncs nothing.
    #[arg(long)]
    pub watch: bool,
}

/// Arguments for `mirrord preview diff` command.
#[derive(Args, Debug)]
pub(super) struct PreviewDiffArgs {
    /// Target whose live spec the manifests are compared with. Same formats as
    /// `mirrord preview start --target`.
    #[arg(short = 't', long)]
    pub target: Option<String>,

    /// Namespace of the target.
    #[arg(short = 'n', long)]
    pub target_namespace: Option<String>,

    #[command(flatten)]
    pub manifests: ManifestSourceArgs,
}

/// Where `mirrord preview start` and `mirrord preview diff` take manifests from instead of the
/// target's live spec.
#[derive(Args, Debug, Default)]
pub(super) struct ManifestSourceArgs {
    /// Kubernetes manifest file or directory to build the preview from, instead of the
    /// target's live spec. Repeat it to pass several.
    ///
    /// Only the target and the ConfigMaps and Secrets its pod uses are taken from the files,
    /// and only where they differ from what is live. Live objects are never changed: the
    /// preview gets its own copies. Replaces `feature.preview.spec_resources` from the config.
    #[arg(long = "resource", value_name = "PATH", value_hint = ValueHint::AnyPath)]
    pub resources: Vec<PathBuf>,

    /// Helm chart to render into manifests and build the preview from, like `--resource`.
    ///
    /// Runs `helm template` with the `helm` on your PATH, under the target's namespace and the
    /// target's name as the release name (see `--release-name`), then handles the rendered
    /// objects exactly like `--resource`. Can be combined with `--resource`. Replaces
    /// `feature.preview.helm` from the config.
    #[arg(long, value_name = "PATH", value_hint = ValueHint::AnyPath)]
    pub chart: Option<PathBuf>,

    /// Values file for `--chart`, passed to `helm template -f` in this order. Repeat it to
    /// pass several. Without it the chart's own `values.yaml` is used, which may not match what
    /// is deployed.
    #[arg(long, value_name = "PATH", value_hint = ValueHint::FilePath, requires = "chart")]
    pub values: Vec<PathBuf>,

    /// Release name to render `--chart` under (`.Release.Name`), when the release is not named
    /// after the target.
    ///
    /// Charts usually build object names from the release name, so with the wrong one the
    /// rendered objects fall outside the target's scope and the preview runs the live spec.
    #[arg(long, value_name = "NAME", requires = "chart")]
    pub release_name: Option<String>,
}

impl PreviewDiffArgs {
    /// Convert CLI arguments to environment variable overrides for config resolution.
    pub fn as_env_vars<'a>(
        &'a self,
        common: &'a PreviewCommonArgs,
    ) -> HashMap<&'static OsStr, Cow<'a, OsStr>> {
        let mut envs = common.as_env_vars();

        if let Some(target) = &self.target {
            envs.insert(
                "MIRRORD_IMPERSONATED_TARGET".as_ref(),
                Cow::Borrowed(target.as_ref()),
            );
        }
        if let Some(namespace) = &self.target_namespace {
            envs.insert(
                "MIRRORD_TARGET_NAMESPACE".as_ref(),
                Cow::Borrowed(namespace.as_ref()),
            );
        }

        envs
    }
}

/// Arguments for `mirrord preview status` command.
#[derive(Args, Debug)]
pub(super) struct PreviewStatusArgs {
    /// Filter preview environments by a Unix shell-style key glob.
    #[arg(long, value_name = "PATTERN", conflicts_with = "key")]
    pub glob: Option<String>,

    /// Namespace to query. Can also be set via `target.namespace` in the mirrord config.
    ///
    /// Defaults to `target.namespace` from the mirrord config, then the kubeconfig default
    /// namespace.
    #[arg(short = 'n', long = "namespace")]
    pub namespace: Option<String>,

    /// Query all namespaces.
    #[arg(short = 'A', long = "all-namespaces", conflicts_with = "namespace")]
    pub all_namespaces: bool,

    /// Show only failed sessions.
    ///
    /// By default, `mirrord preview status` only shows active sessions.
    #[arg(long)]
    pub failed: bool,
}

impl PreviewStatusArgs {
    /// Convert CLI arguments to environment variable overrides for config resolution.
    pub fn as_env_vars<'a>(
        &'a self,
        common: &'a PreviewCommonArgs,
    ) -> HashMap<&'static OsStr, Cow<'a, OsStr>> {
        let mut envs = common.as_env_vars();

        if let Some(namespace) = &self.namespace {
            envs.insert(
                "MIRRORD_TARGET_NAMESPACE".as_ref(),
                Cow::Borrowed(namespace.as_ref()),
            );
        }

        envs
    }
}

/// Arguments for `mirrord preview stop` command.
#[derive(Args, Debug)]
pub(super) struct PreviewStopArgs {
    /// Delete preview environments matching a Unix shell-style key glob.
    #[arg(long, value_name = "PATTERN", conflicts_with = "key")]
    pub glob: Option<String>,

    /// Specific target to delete (optional).
    ///
    /// If provided, only the preview session matching both the key and this target will be
    /// deleted. If not provided, all preview sessions with the given key will be deleted.
    /// `targetless` deletes every session without a target, `targetless/<service>` only the one
    /// of that `mirrord preview up` service.
    #[arg(short = 't', long)]
    pub target: Option<String>,

    /// Namespace to search. Can also be set via `target.namespace` in the mirrord config.
    ///
    /// Defaults to `target.namespace` from the mirrord config, then the kubeconfig default
    /// namespace.
    #[arg(short = 'n', long = "namespace")]
    pub namespace: Option<String>,

    /// Operate on all namespaces.
    #[arg(short = 'A', long = "all-namespaces", conflicts_with = "namespace")]
    pub all_namespaces: bool,
}

/// Arguments for `mirrord preview wake`.
#[derive(Args, Debug)]
pub(super) struct PreviewWakeArgs {
    /// How long (in seconds) to wait for every preview to be ready.
    ///
    /// Defaults to the longest wake timeout of the previews under the key: each one's
    /// `feature.preview.idle.wake_timeout_secs`, or the operator's default without one.
    #[arg(long)]
    pub timeout: Option<u64>,

    /// Ask every preview to wake and return without waiting for its pods.
    #[arg(long)]
    pub no_wait: bool,
}

/// Arguments for `mirrord preview logs`.
#[derive(Args, Debug)]
pub(super) struct PreviewLogsArgs {
    /// Filter preview environments by a Unix shell-style key glob.
    #[arg(long, value_name = "PATTERN", conflicts_with = "key")]
    pub glob: Option<String>,

    /// Only read the environment running against this target.
    ///
    /// Without it, every environment matching the key is read. Can also be set via
    /// `target.path` in the mirrord config. `targetless` reads every environment without a
    /// target, `targetless/<service>` only the one of that `mirrord preview up` service.
    #[arg(short = 't', long)]
    pub target: Option<String>,

    /// Namespace to search. Can also be set via `target.namespace` in the mirrord config.
    ///
    /// Defaults to `target.namespace` from the mirrord config, then the kubeconfig default
    /// namespace.
    #[arg(short = 'n', long = "namespace")]
    pub namespace: Option<String>,

    /// Search all namespaces.
    #[arg(short = 'A', long = "all-namespaces", conflicts_with = "namespace")]
    pub all_namespaces: bool,
}

impl PreviewLogsArgs {
    /// Convert CLI arguments to environment variable overrides for config resolution.
    pub fn as_env_vars<'a>(
        &'a self,
        common: &'a PreviewCommonArgs,
    ) -> HashMap<&'static OsStr, Cow<'a, OsStr>> {
        let mut envs = common.as_env_vars();

        if let Some(target) = &self.target {
            envs.insert(
                "MIRRORD_IMPERSONATED_TARGET".as_ref(),
                Cow::Borrowed(split_targetless_service(target).0.as_ref()),
            );
        }

        if let Some(namespace) = &self.namespace {
            envs.insert(
                "MIRRORD_TARGET_NAMESPACE".as_ref(),
                Cow::Borrowed(namespace.as_ref()),
            );
        }

        envs
    }
}

impl PreviewStopArgs {
    /// Convert CLI arguments to environment variable overrides for config resolution.
    pub fn as_env_vars<'a>(
        &'a self,
        common: &'a PreviewCommonArgs,
    ) -> HashMap<&'static OsStr, Cow<'a, OsStr>> {
        let mut envs = common.as_env_vars();

        if let Some(target) = &self.target {
            envs.insert(
                "MIRRORD_IMPERSONATED_TARGET".as_ref(),
                Cow::Borrowed(split_targetless_service(target).0.as_ref()),
            );
        }
        if let Some(namespace) = &self.namespace {
            envs.insert(
                "MIRRORD_TARGET_NAMESPACE".as_ref(),
                Cow::Borrowed(namespace.as_ref()),
            );
        }

        envs
    }
}

/// Arguments for the `mirrord up` command.
#[derive(Args, Debug)]
pub(super) struct UpArgs {
    /// Path to the mirrord-up config file.
    ///
    /// When using this argument without a value, defaults to `mirrord-up.yaml`
    #[arg(short = 'f', long, value_hint = ValueHint::FilePath, default_value = "mirrord-up.yaml", global = true)]
    pub config_file: PathBuf,

    /// Mode to use for all defined services: `split`, `replace`, `mirror`, or one defined under
    /// `modes` in the config file.
    ///
    /// - `split`: incoming traffic is split between the local and original services using HTTP
    ///   filtering. If no filter is provided, requests whose `baggage` header has the entry
    ///   `mirrord-session={session key}` go to the local service.
    ///
    /// - `replace`: the local service replaces the original one: the target workload is copied and
    ///   scaled down to zero, so all incoming traffic reaches your local process. Any configured
    ///   HTTP filter is ignored. Requires a target that supports copy target with scale down.
    ///
    /// - `mirror`: incoming traffic is mirrored to the local service using HTTP filtering, with
    ///   the same default filter as `split`.
    ///
    /// Overrides the `default_mode` of every service being launched. When
    /// omitted, each service uses the mode from the config file.
    #[arg(short = 'm', long, global = true)]
    pub mode: Option<String>,

    /// Session key, used as the `{{ key }}` template variable.
    ///
    /// Can also be set with the `MIRRORD_KEY` environment variable.
    /// If not provided here or through `MIRRORD_KEY`, a key is generated automatically from the
    /// system username.
    #[arg(short = 'k', long, global = true)]
    pub key: Option<String>,

    /// Start `mirrord ui` in the background.
    ///
    /// *DEPRECATED*: `mirrord ui` is started by default in the background.
    #[arg(short = 'u', long, hide = true)]
    pub ui: bool,

    /// Don't start `mirrord ui` in the background.
    #[arg(long, conflicts_with = "ui")]
    pub no_ui: bool,

    /// Names of the services to launch. When omitted, every service in the
    /// config is launched, except those marked `skip: true`. Naming a
    /// service explicitly overrides its `skip` flag.
    ///
    /// A service named like a subcommand (`init`, `list`) goes after `--`, e.g.
    /// `mirrord up -- list`.
    #[arg(value_name = "SERVICE")]
    pub services: Vec<String>,

    /// Kube context to use from Kubeconfig
    #[arg(long, global = true)]
    pub context: Option<Arc<str>>,

    /// Experimental: hold this service's program at its entry point until an IDE releases it, so
    /// a debugger attaches before its first line runs. A .NET program, and every .NET program the
    /// service starts, is held at its runtime's startup instead, on a diagnostic port `up` serves.
    /// That pause needs .NET 5 or later: an older runtime doesn't read the port, and runs on
    /// without being held.
    ///
    /// Repeat it to hold several services, e.g. `--debug api --debug web`. Each one must be
    /// among the services launched, and run with `type: exec`.
    ///
    /// Experimental, so it's hidden from help and may still change.
    #[arg(long, hide = true, value_name = "SERVICE")]
    pub debug: Vec<String>,

    /// Experimental: how to report the run. `json` writes one JSON event per line on stdout, for
    /// IDE extensions: the services' output, progress and ends, and as the last line, the run's
    /// error. `mirrord/up/src/output.rs` lists the events.
    ///
    /// `json` never prompts, so a service whose target can't be found fails the run. It needs
    /// `--no-ui`, since `mirrord ui` prints to stdout.
    ///
    /// Experimental, so it's hidden from help and may still change.
    #[arg(long, hide = true, default_value_t, requires_if("json", "no_ui"))]
    pub output: UpOutputFormat,

    /// Subcommand. When absent, `mirrord up` runs the sessions defined in
    /// the config file. `init` ignores the flags above, and `list` reads only `-f`, `-k`, `-m`
    /// and `--context`.
    #[command(subcommand)]
    pub command: Option<UpSubcommand>,
}

/// Output formats of a `mirrord up` run, its `--output`.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, ValueEnum, Display)]
#[strum(serialize_all = "lowercase")]
pub(super) enum UpOutputFormat {
    /// Lines for people.
    #[default]
    Text,
    /// One JSON event per line, for IDE extensions.
    Json,
}

impl From<UpOutputFormat> for mirrord_up::OutputFormat {
    fn from(format: UpOutputFormat) -> Self {
        match format {
            UpOutputFormat::Text => Self::Text,
            UpOutputFormat::Json => Self::Json,
        }
    }
}

/// Output formats of `mirrord up list`.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, ValueEnum, Display)]
#[strum(serialize_all = "lowercase")]
pub(super) enum UpListFormat {
    /// One block per service, for people to read.
    #[default]
    Pretty,
    /// One JSON document for IDE extensions, in the shape `mirrord_up::UpListing` defines.
    Json,
}

/// The default output of `mirrord up init` and `mirrord wizard --tui`.
pub(super) const UP_INIT_DEFAULT_OUTPUT: &str = "mirrord-up.yaml";

#[derive(Subcommand, Debug)]
pub(super) enum UpSubcommand {
    /// Launch an interactive wizard that generates a skeleton mirrord-up.yaml.
    Init {
        /// Default path for the generated config (overrideable in the wizard).
        #[arg(short = 'o', long, value_hint = ValueHint::FilePath, default_value = UP_INIT_DEFAULT_OUTPUT)]
        output: PathBuf,
    },

    /// Print every service in the config file as `mirrord up` would run it, without starting
    /// anything.
    ///
    /// Touches no cluster and asks nothing. Skipped services are listed too.
    List {
        /// Format output for terminal display or IDE extensions.
        #[arg(long, default_value_t)]
        format: UpListFormat,
    },
}
/// `mirrord attach` args.
#[cfg(windows)]
#[derive(Args, Debug)]
pub(super) struct AttachArgs {
    /// APC selection attests a debugger stop before application execution.
    ///
    /// When the flag is absent, falls back to the `MIRRORD_INJECTION_METHOD` environment
    /// variable, then to `load-library`. `attach` is invoked by the IDE extension, which is
    /// exactly the case the env fallback exists for.
    #[arg(
        long,
        hide = true,
        env = MIRRORD_INJECTION_METHOD_ENV,
        default_value = "load-library",
        value_parser = InjectionMethod::parse_attach
    )]
    pub injection_method: InjectionMethod,

    /// PID of the target process to attach to.
    pub pid: u32,
}

/// `mirrord pitm` args.
#[cfg(windows)]
#[derive(Args, Debug)]
pub(super) struct PitmArgs {
    /// Windows DLL injection method.
    ///
    /// When the flag is absent, `pitm` takes `MIRRORD_INJECTION_METHOD` from the child's
    /// environment, then falls back to `load-library` (see `pitm::child_environment`).
    /// The flag carries no clap `env` fallback so that an explicit choice can be told apart
    /// from the plugin's per-run value.
    #[arg(long, hide = true, value_parser = InjectionMethod::parse)]
    pub injection_method: Option<InjectionMethod>,

    /// Target executable followed by its arguments. Everything after `--`
    /// is forwarded verbatim to the child process.
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        required = true,
        num_args = 1..,
    )]
    pub command: Vec<String>,
}

pub const UI_DEFAULT_PORT: u16 = 59281;

/// Arguments for the `mirrord ui` command.
#[derive(Args, Debug)]
pub struct UiCommonArgs {
    /// Port to serve the UI on.
    #[arg(short = 'p', long, default_value_t = UI_DEFAULT_PORT)]
    pub port: u16,

    /// Run the command, including the UI, but do not automatically open the browser.
    #[arg(long)]
    pub no_browser: bool,

    /// Load config from config file. Only `baggage`, which routes requests to a particular
    /// operator, is read.
    ///
    /// When using -f flag without a value, defaults to "./.mirrord/mirrord.json"
    #[arg(short = 'f', long, value_hint = ValueHint::FilePath, default_missing_value = "./.mirrord/mirrord.json", num_args = 0..=1)]
    pub config_file: Option<PathBuf>,
}

/// `mirrord ui` subcommands.
#[derive(Subcommand, Debug)]
pub enum UiSubcommand {
    /// Start the local mirrord daemon if needed and open its Web UI.
    Start,

    /// Stop the local mirrord daemon if no sessions still depend on its shared services.
    #[command(alias = "kill")]
    Stop,
}

/// Arguments for the `mirrord chaos` command.
#[derive(Args, Debug)]
pub struct ChaosArgs {
    /// Subcommand to use with `mirrord chaos`.
    #[command(subcommand)]
    pub command: ChaosSubcommand,

    /// Format to print output in.
    #[arg(long, default_value_t, global = true)]
    pub format: ChaosFormat,
}

impl ChaosArgs {
    /// Retrieve the `session_id` that this command targets.
    pub fn session_id(&self) -> &str {
        match &self.command {
            ChaosSubcommand::List { session_id, .. }
            | ChaosSubcommand::Add { session_id, .. }
            | ChaosSubcommand::Edit { session_id, .. }
            | ChaosSubcommand::Delete { session_id, .. } => session_id,
        }
    }

    /// Retrieve the `file_path` that this command specifies. Returns `None` if not specified.
    pub fn file_path(&self) -> Option<&PathBuf> {
        match &self.command {
            ChaosSubcommand::List { .. } | ChaosSubcommand::Delete { .. } => None,
            ChaosSubcommand::Add { file_path, .. } | ChaosSubcommand::Edit { file_path, .. } => {
                file_path.as_ref()
            }
        }
    }

    /// Retrieve the `rule_id` that this command specifies. Returns `None` if not specified.
    pub fn rule_id(&self) -> Option<&str> {
        match &self.command {
            ChaosSubcommand::List { rule_id, .. } | ChaosSubcommand::Delete { rule_id, .. } => {
                rule_id.as_deref()
            }
            ChaosSubcommand::Edit { rule_id, .. } => Some(rule_id),
            ChaosSubcommand::Add { .. } => None,
        }
    }

    /// Returns `true` if this command expects a JSON response body.
    pub fn returns_json(&self) -> bool {
        match &self.command {
            ChaosSubcommand::Delete { rule_id: None, .. } => false,
            ChaosSubcommand::List { .. }
            | ChaosSubcommand::Add { .. }
            | ChaosSubcommand::Edit { .. }
            | ChaosSubcommand::Delete { .. } => true,
        }
    }

    /// Returns `true` if this command expects a chaos rule as input.
    pub fn expects_rule(&self) -> bool {
        match &self.command {
            ChaosSubcommand::Add { .. } | ChaosSubcommand::Edit { .. } => true,
            ChaosSubcommand::List { .. } | ChaosSubcommand::Delete { .. } => false,
        }
    }
}

/// `mirrord chaos` subcommands.
#[derive(Subcommand, Debug)]
pub enum ChaosSubcommand {
    /// List existing rules or a specific rule for this session.
    #[command(visible_alias = "get", visible_alias = "ls")]
    List {
        /// Session on which to list rules.
        #[arg(short = 's', long)]
        session_id: String,

        /// Specific rule to show. If absent, all rules for this session are listed.
        #[arg(short = 'r', long)]
        rule_id: Option<String>,
    },

    /// Add a new rule or rules to this session from `stdin`. If --file_path is provided, reads from
    /// the file instead.
    #[command(visible_alias = "post")]
    Add {
        /// Session on which to add rules.
        #[arg(short = 's', long)]
        session_id: String,

        /// JSON file containing the chaos rule definition or definitions.
        #[arg(short = 'f', long)]
        file_path: Option<PathBuf>,
    },

    /// Edit an existing rule for this session from `stdin`. If --file_path is provided, reads from
    /// the file instead.
    #[command(visible_alias = "put")]
    Edit {
        /// Session on which to edit rule.
        #[arg(short = 's', long)]
        session_id: String,

        /// Rule to edit.
        #[arg(short = 'r', long)]
        rule_id: String,

        /// JSON file containing the chaos rule definition.
        #[arg(short = 'f', long)]
        file_path: Option<PathBuf>,
    },

    /// Delete existing rules or a specific rule for this session.
    #[command(visible_alias = "remove", visible_alias = "rm")]
    Delete {
        /// Session on which to delete rules.
        #[arg(short = 's', long)]
        session_id: String,

        /// Specific rule to delete. If absent, all rules for this session are cleared.
        #[arg(short = 'r', long)]
        rule_id: Option<String>,
    },
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum, Default, Display)]
#[strum(serialize_all = "lowercase")]
pub(crate) enum ChaosFormat {
    /// Pretty-print output. For output that can be used in scripting, use `json` instead.
    #[default]
    Pretty,

    /// Print output in JSON.
    Json,

    /// Don't print anything to `stdout` (still prints errors to `stderr`).
    Silent,
}

/// Arguments for the `mirrord replay` command.
#[derive(Args, Debug)]
pub struct ReplayArgs {
    /// Subcommand to use with `mirrord replay`.
    #[command(subcommand)]
    pub command: ReplaySubcommand,

    /// Local session to use, as `mirrord session list` prints it. Can be omitted while exactly
    /// one local session is running.
    #[arg(short = 's', long, global = true)]
    pub session_id: Option<String>,

    /// Format to print output in.
    #[arg(long, default_value_t, global = true)]
    pub format: ReplayFormat,
}

/// `mirrord replay` subcommands.
#[derive(Subcommand, Debug)]
pub enum ReplaySubcommand {
    /// List the HTTP requests that the session received.
    #[command(visible_alias = "ls")]
    List,

    /// Show one request with its headers and body, the response to it and its latest replays.
    #[command(visible_alias = "get")]
    Show {
        /// Id of the request, as `mirrord replay list` prints it.
        id: u64,
    },

    /// Send one request to your application again and print the response.
    ///
    /// The request goes straight to your application, so the client that made the original
    /// request is not involved.
    Send {
        /// Id of the request, as `mirrord replay list` prints it.
        id: u64,

        /// Header to set on the replayed request, replacing its original value. Can be repeated
        /// for different headers.
        #[arg(short = 'H', long = "header", value_name = "NAME: VALUE")]
        headers: Vec<String>,

        /// Header to leave out of the replayed request. Can be repeated for different headers.
        #[arg(long = "remove-header", value_name = "NAME")]
        remove_headers: Vec<String>,
    },
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum, Default, Display)]
#[strum(serialize_all = "lowercase")]
pub(crate) enum ReplayFormat {
    /// Print output for reading in a terminal. For output that a script can parse, use `json`.
    #[default]
    Pretty,

    /// Print output in JSON.
    Json,
}

/// Arguments for the `mirrord session` command.
#[derive(Args, Debug)]
pub struct SessionArgs {
    /// Arguments shared across `mirrord session` commands.
    #[command(flatten)]
    pub common: SessionCommonArgs,

    /// Subcommand to use with `mirrord session`.
    #[command(subcommand)]
    pub command: Option<LocalSessionCommand>,
}

/// Arguments shared across `mirrord session` commands.
#[derive(Args, Clone, Debug)]
pub struct SessionCommonArgs {
    /// Namespace to operate on. Can also be set via `target.namespace` in the mirrord config.
    #[arg(short = 'n', long = "namespace", global = true)]
    pub namespace: Option<String>,

    /// Operate on all namespaces.
    #[arg(
        short = 'A',
        long = "all-namespaces",
        conflicts_with = "namespace",
        global = true
    )]
    pub all_namespaces: bool,

    /// Load config from config file.
    ///
    /// When using `-f` without a value, defaults to `"./.mirrord/mirrord.json"`.
    #[arg(
        short = 'f',
        long,
        value_hint = ValueHint::FilePath,
        default_missing_value = "./.mirrord/mirrord.json",
        num_args = 0..=1,
        global = true
    )]
    pub config_file: Option<PathBuf>,
}

/// `mirrord session` subcommands.
#[derive(Subcommand, Debug)]
pub enum LocalSessionCommand {
    /// List mirrord sessions currently running locally and in the cluster.
    #[command(visible_alias = "ls")]
    List(SessionListArgs),

    /// Stop a local mirrord session.
    #[command(alias = "delete", alias = "kill")]
    Stop(SessionDeleteArgs),
}

impl Default for LocalSessionCommand {
    fn default() -> Self {
        LocalSessionCommand::List(SessionListArgs::default())
    }
}

/// Arguments for listing local and in-cluster mirrord sessions.
#[derive(Args, Debug, Default)]
pub struct SessionListArgs {
    /// Format output for terminal display or scripting.
    #[arg(long, default_value_t)]
    pub format: SessionListFormat,

    /// Only list sessions started with this `key`.
    ///
    /// `key` is the session identifier set via `mirrord exec --key`, `MIRRORD_KEY`, or the
    /// `key` config field. When given, the listing is filtered to sessions carrying that exact
    /// key — local sessions are matched in-process, and in-cluster sessions are queried with a
    /// `spec.session.key` field selector. When omitted, all sessions are listed.
    #[arg(long)]
    pub key: Option<String>,
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, ValueEnum, Display)]
#[strum(serialize_all = "lowercase")]
pub enum SessionListFormat {
    #[default]
    Pretty,
    Json,
}

/// Arguments for deleting local mirrord sessions.
#[derive(Args, Debug)]
pub struct SessionDeleteArgs {
    /// Session ID to kill.
    #[arg(required_unless_present = "key")]
    pub id: Option<String>,

    /// Stop all local sessions with this key.
    #[arg(short = 'k', long, conflicts_with = "id")]
    pub key: Option<String>,
}

/// Arguments for the `mirrord kill` command.
#[derive(Args, Debug)]
pub struct KillArgs {
    /// Arguments shared across `mirrord session` commands.
    #[command(flatten)]
    pub common: SessionCommonArgs,

    /// Session selection for the kill operation.
    #[command(flatten)]
    pub delete: SessionDeleteArgs,
}

#[cfg(test)]
mod tests {
    use clap::{CommandFactory, Parser, error::ErrorKind};
    use clap_complete::{Shell, generate};
    use rstest::rstest;

    use super::*;

    /// `attach` cannot use IAT, an unknown method names the ones that exist, and the flag stays
    /// out of the help.
    #[cfg(windows)]
    #[test]
    fn windows_injection_methods_are_hidden_and_validated() {
        let error = Cli::try_parse_from(["mirrord", "attach", "--injection-method", "iat", "123"])
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("iat requires a newly created process"),
            "{error}"
        );
        for command in ["exec", "pitm", "attach"] {
            let error =
                Cli::try_parse_from(["mirrord", command, "--injection-method", "unknown", "123"])
                    .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("expected load-library, apc or iat"),
                "{command}: {error}"
            );
            let mut definition = Cli::command();
            let subcommand = definition.find_subcommand_mut(command).unwrap();
            assert!(
                !subcommand
                    .render_long_help()
                    .to_string()
                    .contains("injection-method")
            );
        }
    }

    /// Guards the clap definition, in particular the coexistence of `up`'s
    /// positional `services` list with the `init` subcommand.
    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[rstest]
    #[case(&["mirrord", "config", "set", "kube_context", "wawel"])]
    #[case(&["mirrord", "config", "set", "operator", "true"])]
    #[case(&["mirrord", "config", "set", "agent.ttl", "-1"])]
    #[case(&["mirrord", "config", "unset", "kube_context"])]
    fn valid_global_config_commands_parse(#[case] args: &[&str]) {
        assert!(Cli::try_parse_from(args).is_ok());
    }

    #[rstest]
    #[case(&["mirrord", "config"])]
    #[case(&["mirrord", "config", "set"])]
    #[case(&["mirrord", "config", "set", "operator"])]
    #[case(&[
        "mirrord",
        "config",
        "set",
        "operator",
        "true",
        "telemetry",
        "false"
    ])]
    #[case(&["mirrord", "config", "unset"])]
    #[case(&["mirrord", "config", "unset", "operator", "telemetry"])]
    #[case(&["mirrord", "config", "show"])]
    fn invalid_global_config_commands_are_rejected(#[case] args: &[&str]) {
        assert!(Cli::try_parse_from(args).is_err());
    }

    #[test]
    fn global_config_help_describes_global_file() {
        let error = Cli::try_parse_from(["mirrord", "config", "--help"]).unwrap_err();

        assert_eq!(error.kind(), ErrorKind::DisplayHelp);
        assert!(error.to_string().contains("~/.mirrord/mirrord.json"));
    }

    #[rstest]
    #[case(&["mirrord", "config", "set", "--help"], "<PATH> <VALUE>")]
    #[case(&["mirrord", "config", "unset", "--help"], "<PATH>")]
    fn global_config_help_describes_positional_arguments(
        #[case] args: &[&str],
        #[case] usage: &str,
    ) {
        let error = Cli::try_parse_from(args).unwrap_err();

        assert_eq!(error.kind(), ErrorKind::DisplayHelp);
        assert!(error.to_string().contains(usage));
    }

    #[test]
    fn completions_only_include_user_facing_commands() {
        let command = Cli::command();
        let hidden_subcommands = command
            .get_subcommands()
            .filter(|subcommand| subcommand.is_hide_set())
            .map(clap::Command::get_name)
            .collect::<Vec<_>>();
        let visible_subcommands = command
            .get_subcommands()
            .filter(|subcommand| subcommand.is_hide_set().not())
            .map(clap::Command::get_name)
            .collect::<Vec<_>>();

        let mut command = Cli::command_for_completions();
        let mut completions = Vec::new();
        generate(Shell::Fish, &mut command, "mirrord", &mut completions);
        let completions = String::from_utf8(completions).unwrap();
        let top_level_completion = |subcommand: &str| {
            format!(
                "complete -c mirrord -n \"__fish_mirrord_needs_command\" -f -a \"{subcommand}\" -d"
            )
        };

        for subcommand in hidden_subcommands {
            assert!(
                completions
                    .contains(&top_level_completion(subcommand))
                    .not(),
                "hidden subcommand `{subcommand}` was included in completions"
            );
        }
        for subcommand in visible_subcommands {
            assert!(
                completions.contains(&top_level_completion(subcommand)),
                "user-facing subcommand `{subcommand}` was omitted from completions"
            );
        }
    }

    #[test]
    fn up_parses_positional_services() {
        let cli = Cli::try_parse_from(["mirrord", "up", "svc-a", "svc-b"]).unwrap();
        let Commands::Up(args) = cli.commands else {
            panic!("expected `up` command");
        };
        assert_eq!(args.services, vec!["svc-a".to_owned(), "svc-b".to_owned()]);
        assert!(args.command.is_none());
    }

    #[test]
    fn up_init_subcommand_still_parses() {
        let cli = Cli::try_parse_from(["mirrord", "up", "init"]).unwrap();
        let Commands::Up(args) = cli.commands else {
            panic!("expected `up` command");
        };
        assert!(args.services.is_empty());
        assert!(matches!(args.command, Some(UpSubcommand::Init { .. })));
    }

    fn up_args(args: &[&str]) -> UpArgs {
        let cli = Cli::try_parse_from(args).expect("the `up` arguments parse");
        let Commands::Up(args) = cli.commands else {
            panic!("expected `up` command");
        };
        *args
    }

    #[test]
    fn up_list_defaults_to_pretty_output() {
        let args = up_args(&["mirrord", "up", "list"]);
        assert!(args.services.is_empty(), "`list` is the subcommand");
        assert!(matches!(
            args.command,
            Some(UpSubcommand::List {
                format: UpListFormat::Pretty
            })
        ));
    }

    /// After `--`, `list` is a service to launch, which is how a service named `list` runs.
    #[test]
    fn up_list_after_double_dash_is_a_service() {
        let args = up_args(&["mirrord", "up", "--", "list"]);
        assert_eq!(args.services, ["list"]);
        assert!(args.command.is_none(), "{:?}", args.command);
    }

    /// `-f`, `-k`, `-m` and `--context` reach `up list` whether they come before or after it.
    #[rstest]
    #[case::before(&["mirrord", "up", "-f", "x.yaml", "-k", "demo", "-m", "mirror", "--context", "staging", "list", "--format", "json"])]
    #[case::after(&["mirrord", "up", "list", "-f", "x.yaml", "-k", "demo", "-m", "mirror", "--context", "staging", "--format", "json"])]
    fn up_list_reads_the_up_flags_on_either_side(#[case] args: &[&str]) {
        let args = up_args(args);
        assert_eq!(args.config_file, PathBuf::from("x.yaml"));
        assert_eq!(args.key.as_deref(), Some("demo"));
        assert_eq!(args.mode.as_deref(), Some("mirror"));
        assert_eq!(args.context.as_deref(), Some("staging"));
        assert!(args.services.is_empty());
        assert!(matches!(
            args.command,
            Some(UpSubcommand::List {
                format: UpListFormat::Json
            })
        ));
    }

    #[test]
    fn up_debug_names_a_launched_service() {
        let args = up_args(&["mirrord", "up", "api", "--debug", "api"]);
        assert_eq!(args.services, ["api"]);
        assert_eq!(args.debug, ["api"]);
        assert!(args.command.is_none());
    }

    #[rstest]
    #[case(
        &["mirrord", "db-branches", "connections"],
        DbBranchesConnectionsFormat::Pretty
    )]
    #[case(
        &["mirrord", "db-branches", "connections", "--format", "json"],
        DbBranchesConnectionsFormat::Json
    )]
    fn db_branches_connections_parses_format(
        #[case] args: &[&str],
        #[case] expected_format: DbBranchesConnectionsFormat,
    ) {
        let cli = Cli::try_parse_from(args).unwrap();
        let Commands::DbBranches(args) = cli.commands else {
            panic!("expected `db-branches` command");
        };
        let DbBranchesCommand::Connections { format } = args.command else {
            panic!("expected `connections` command");
        };

        assert_eq!(format, expected_format);
    }

    #[rstest]
    #[case(&["mirrord", "db-branches", "-n", "dev", "stop", "branch"])]
    #[case(&["mirrord", "db-branches", "stop", "branch", "-n", "dev"])]
    #[case(&["mirrord", "session", "-A", "list"])]
    #[case(&["mirrord", "session", "list", "-A"])]
    #[case(&["mirrord", "preview", "-f", "config.json", "status"])]
    #[case(&["mirrord", "preview", "status", "-f", "config.json"])]
    #[case(&["mirrord", "operator", "session", "-f", "config.json", "stop", "--all"])]
    #[case(&["mirrord", "operator", "session", "stop", "--all", "-f", "config.json"])]
    fn global_management_flags_parse_before_and_after_subcommands(#[case] args: &[&str]) {
        Cli::try_parse_from(args).unwrap();
    }

    #[rstest]
    #[case(&["mirrord", "db-branches", "destroy", "branch"])]
    #[case(&["mirrord", "session", "delete", "session-id"])]
    #[case(&["mirrord", "session", "kill", "session-id"])]
    #[case(&["mirrord", "operator", "session", "kill", "--id", "ff"])]
    #[case(&["mirrord", "operator", "session", "kill-all"])]
    fn compatibility_commands_still_parse(#[case] args: &[&str]) {
        Cli::try_parse_from(args).unwrap();
    }

    #[rstest]
    #[case(&["mirrord", "exec", "-k", "dev", "binary"])]
    #[case(&["mirrord", "up", "-k", "dev"])]
    #[case(&["mirrord", "session", "stop", "-k", "dev"])]
    #[case(&["mirrord", "kill", "-k", "dev"])]
    fn key_short_flag_parses(#[case] args: &[&str]) {
        Cli::try_parse_from(args).unwrap();
    }

    /// The multi-cluster session names the operator reports are the session id behind a prefix, so
    /// `--id` takes them as they are read.
    #[rstest]
    #[case("b537fef3e6b4042d", 0xb537fef3e6b4042d)]
    #[case("mc-b537fef3e6b4042d", 0xb537fef3e6b4042d)]
    #[case("mc-copy-b537fef3e6b4042d", 0xb537fef3e6b4042d)]
    #[case("FF", 0xff)]
    fn hex_id_accepts_multi_cluster_names(#[case] raw: &str, #[case] expected: u64) {
        assert_eq!(hex_id(raw).unwrap(), expected);
    }

    #[rstest]
    #[case("")]
    #[case("mc-")]
    #[case("nonsense")]
    #[case("mc-nonsense")]
    fn hex_id_rejects_non_ids(#[case] raw: &str) {
        assert!(hex_id(raw).is_err());
    }

    #[rstest]
    #[case("3030:152.37.110.132:3038", "127.0.0.1:3030", "152.37.110.132", "3038")]
    #[case("152.37.110.132:3038", "127.0.0.1:3038", "152.37.110.132", "3038")]
    fn parse_valid_mapping_ip(
        #[case] input: &str,
        #[case] expected_local: &str,
        #[case] expected_remote_addr: &str,
        #[case] expected_remote_port: &str,
    ) {
        let expected = AddrPortMapping {
            local: expected_local.parse().unwrap(),
            remote: (
                RemoteAddr::Ip(expected_remote_addr.parse().unwrap()),
                expected_remote_port.parse().unwrap(),
            ),
        };
        assert_eq!(AddrPortMapping::from_str(input).unwrap(), expected);
    }

    #[rstest]
    #[case("3030:its.a.hostname:3038", "127.0.0.1:3030", "its.a.hostname", "3038")]
    #[case("stringy.gov.biz:3038", "127.0.0.1:3038", "stringy.gov.biz", "3038")]
    fn parse_valid_mapping_hostname(
        #[case] input: &str,
        #[case] expected_local: &str,
        #[case] expected_remote_addr: &str,
        #[case] expected_remote_port: &str,
    ) {
        let expected = AddrPortMapping {
            local: expected_local.parse().unwrap(),
            remote: (
                RemoteAddr::Hostname(expected_remote_addr.to_owned()),
                expected_remote_port.parse().unwrap(),
            ),
        };
        assert_eq!(AddrPortMapping::from_str(input).unwrap(), expected);
    }

    #[rstest]
    #[case("3030:152.37.110.132:3038:2027")]
    #[case("152.37.110.132:3030:3038")]
    #[case("3030:152.37.110.132:0")]
    #[case("3o3o:152.37.110.132:3o38")]
    #[case("30303030:152.37.110.132:3038")]
    #[case("")]
    #[should_panic]
    fn parse_invalid_mapping(#[case] input: &str) {
        AddrPortMapping::from_str(input).unwrap();
    }

    #[test]
    fn runtime_args_parsing() {
        let command = "mirrord container -t deploy/test podman run -it --rm debian";
        let result = Cli::parse_from(command.split(' '));

        let Commands::Container(container) = result.commands else {
            panic!("cli command didn't parse into container command, got: {result:#?}")
        };

        let (runtime_args, _) = container.into_parts();

        assert_eq!(runtime_args.runtime, ContainerRuntime::Podman);

        let ContainerRuntimeCommand::Run { runtime_args } = runtime_args.command else {
            panic!("expected run command");
        };

        assert_eq!(runtime_args, vec!["-it", "--rm", "debian"]);
    }

    #[test]
    fn runtime_args_parsing_with_seperator() {
        let command = "mirrord container -t deploy/test -- podman run -it --rm debian";
        let result = Cli::parse_from(command.split(' '));

        let Commands::Container(container) = result.commands else {
            panic!("cli command didn't parse into container command, got: {result:#?}")
        };

        let (runtime_args, _) = container.into_parts();

        assert_eq!(runtime_args.runtime, ContainerRuntime::Podman);

        let ContainerRuntimeCommand::Run { runtime_args } = runtime_args.command else {
            panic!("expected run command");
        };

        assert_eq!(runtime_args, vec!["-it", "--rm", "debian"]);
    }
}
