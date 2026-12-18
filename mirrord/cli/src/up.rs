//! The `mirrord up` command - runs multiple mirrord sessions from a `mirrord-up.yaml` file.

use std::{
    collections::{HashMap, HashSet},
    io::{ErrorKind, IsTerminal},
    ops::Not,
    path::{Path, PathBuf},
    sync::Arc,
};

use futures::StreamExt;
use miette::Diagnostic;
use mirrord_analytics::{
    AnalyticValue, Analytics, AnalyticsReporter, CollectAnalytics, Reporter, SanitizedString,
    UpSessionDbBranch,
};
use mirrord_config::{LayerConfig, config::EnvKey, target::Target};
use mirrord_kube::api::kubernetes::resolve_kube_context;
use mirrord_operator::{
    client::{OperatorApi, UpSession},
    crd::session::UpSessionInfo,
};
use mirrord_progress::NullProgress;
use mirrord_sessions_manager_client::{
    AgentSelector, OperatorTransport, SessionsManagerClientError, TaskWatcher,
};
use mirrord_up::{
    InitError, Printer, ReadyTracker, SERVICE_NAME_ENV, ServiceMode, SubprocessCfg, TaskOwners,
    TaskWatch, UpConfig, UpError, UpListing, WorkloadSource, load_up_config, run_wizard,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::time::Instant;
use uuid::Uuid;

use crate::{
    config::{UI_DEFAULT_PORT, UiCommonArgs, UpArgs, UpListFormat, UpSubcommand},
    connection::{operator_sessions_manager_client, serverless_scope},
    data::{AuthStore, GlobalConfig, UserData},
    error::CliError,
    session_store::{LiveSessionStore, SessionStoreError},
    ui::ui_command,
    util::mirrord_dir,
};

pub(crate) mod checks;
pub(crate) mod login;

use checks::{CopyModeConflict, NoOperator, Unservable};

/// Each session-key and config file pair (hashed into the directory name) gets one store.
/// Multiple runs of the up command (and therefore multiple up supervisors) can share the same
/// store.
#[derive(Default, Serialize, Deserialize)]
struct MirrordUpStore {
    /// pid of each run (one per supervisor) in this store
    supervisor_pids: HashSet<u32>,
}

impl MirrordUpStore {
    /// Runs with the same key share a store even when the terminals use different paths to the file.
    fn session_dir(config_file: &Path, key: &EnvKey) -> std::io::Result<PathBuf> {
        let path = dunce::canonicalize(config_file)?;
        let mut hash = Sha256::new();
        hash.update(path.as_os_str().as_encoded_bytes());
        // A path cannot contain a nul byte, so the key can be any string.
        hash.update([0]);
        hash.update(key.as_str().as_bytes());

        Ok(Self::try_sessions_dir()?.join(hex::encode(hash.finalize())))
    }
}

impl LiveSessionStore for MirrordUpStore {
    type SessionsDirError = std::io::Error;

    const SESSIONS_DIR_NAME: &str = "mirrord-up";

    fn try_sessions_dir() -> Result<PathBuf, Self::SessionsDirError> {
        Ok(mirrord_dir::get_path_and_create_with_fallback()?.join(Self::SESSIONS_DIR_NAME))
    }

    fn is_empty(&self) -> bool {
        self.supervisor_pids.is_empty()
    }
}

#[cfg(test)]
impl crate::session_store::tests::TestStore for MirrordUpStore {
    fn pids(&mut self) -> &mut HashSet<u32> {
        &mut self.supervisor_pids
    }
}

#[cfg(test)]
pub(crate) fn test_store() -> impl crate::session_store::tests::TestStore {
    MirrordUpStore::default()
}

/// Keep the resolved directory until shutdown, even if the config file is deleted during the run.
#[must_use = "unregister the supervisor after launch returns"]
struct SupervisorRegistration {
    session_dir: PathBuf,
}

impl SupervisorRegistration {
    async fn register(config_file: &Path, key: &EnvKey) -> Result<Self, UpCliError> {
        let session_dir =
            MirrordUpStore::session_dir(config_file, key).map_err(UpCliError::SessionDirectory)?;

        MirrordUpStore::update(&session_dir, MirrordUpStore::LOCK_TIMEOUT, |store| {
            store.supervisor_pids.insert(std::process::id());
        })
        .await?;

        Ok(Self { session_dir })
    }

    async fn unregister(self) -> Result<(), SessionStoreError> {
        let timeout = MirrordUpStore::LOCK_TIMEOUT;
        let Some(mut session) = MirrordUpStore::lock_existing_session(
            &self.session_dir,
            Instant::now() + timeout,
            timeout,
        )
        .await?
        else {
            return Ok(());
        };

        session.store.supervisor_pids.remove(&std::process::id());
        session.write_or_remove().await
    }
}

/// Context for sessions started by `mirrord up`.
#[derive(Clone, Debug)]
pub(crate) struct MirrordUp {
    pub(crate) auto_queue_splitting: bool,
    /// The service the session runs.
    pub(crate) service: Arc<str>,
}

impl MirrordUp {
    /// `mirrord up` sets both its resolved config and the service name on every session it
    /// starts, so a session missing either wasn't started by it.
    pub(crate) fn from_env() -> Option<Self> {
        std::env::var_os(mirrord_up::RESOLVED_CONFIG_ENV)?;
        let service = std::env::var(SERVICE_NAME_ENV).ok()?;
        Some(Self {
            auto_queue_splitting: true,
            service: service.into(),
        })
    }

    pub(crate) fn session(&self) -> UpSession {
        UpSession {
            info: UpSessionInfo {
                auto_queue_splitting: self.auto_queue_splitting.then_some(true),
            },
            service: self.service.clone(),
        }
    }
}

#[derive(Debug, Error, Diagnostic)]
pub enum UpCliError {
    #[error(transparent)]
    #[diagnostic(transparent)]
    Up(#[from] UpError),

    #[error(transparent)]
    Init(Box<InitError>),

    #[error("mirrord-up.yaml file not found.")]
    #[diagnostic(help(
        "Running `mirrord up` requires a `mirrord-up.yaml` configuration file.
- You can create one with `mirrord up init`, or;
- If the file is in another directory, run it with `mirrord up -f <file-path.yaml>`.
        "
    ))]
    ConfigNotFound,

    #[error("Failed to resolve the mirrord up session directory: {0}")]
    SessionDirectory(#[source] std::io::Error),

    #[error("Failed to register the mirrord up supervisor: {0}")]
    Registration(#[from] SessionStoreError),

    /// A service's operator couldn't be used though its config requires one, or couldn't tell
    /// what its DB branching request resolves to, or rejected it. Shown as the session would show it (including its help, e.g. to upgrade the
    /// operator), prefixed with the service.
    #[error("{service}: {error}")]
    #[diagnostic(forward(error))]
    DbBranches {
        service: Arc<str>,
        error: Box<CliError>,
    },

    /// A mode's `db_branching` line asks for DB branches that can't be had. The reason and what
    /// else the user can do come from [`Unservable`].
    #[error("{service}: mode `{mode}` sets `db_branching`, but {reason}")]
    #[diagnostic(help(
        "To run against the source databases, set `db_branching: off` for mode `{mode}` in \
         mirrord-up.yaml. {hint}"
    ))]
    ModeDbBranchesUnservable {
        service: Arc<str>,
        mode: Arc<str>,
        reason: Box<Unservable>,
        hint: &'static str,
    },

    /// A mode's `queues` line asks for queue splitting, but the service's cluster has no usable
    /// mirrord operator to split them.
    #[error(
        "{service}: mode `{mode}` sets `queues`, but there is no usable mirrord operator: {reason}"
    )]
    #[diagnostic(help(
        "Queue splitting needs the mirrord operator. Remove `queues` from mode `{mode}` in \
         mirrord-up.yaml to run without requiring it."
    ))]
    ModeQueuesNoOperator {
        service: Arc<str>,
        mode: Arc<str>,
        reason: NoOperator,
    },

    /// A mode's `queues` line asks for queue splitting, but the service's operator splits no
    /// queues: its queue splitting is off, or its license doesn't include it.
    #[error(
        "{service}: mode `{mode}` sets `queues`, but the mirrord operator doesn't split queues"
    )]
    #[diagnostic(help(
        "Enable queue splitting in the mirrord operator, or remove `queues` from mode `{mode}` in \
         mirrord-up.yaml to run without requiring it."
    ))]
    ModeQueuesUnsupported { service: Arc<str>, mode: Arc<str> },

    /// A mode's `db_branching` line sets a copy mode, which the service's operator is too old to
    /// apply.
    #[error(
        "{service}: mode `{mode}` sets a copy mode in `db_branching`, but the mirrord operator \
         doesn't support overriding it"
    )]
    #[diagnostic(help(
        "Upgrade the mirrord operator, or change `db_branching` for mode `{mode}` in \
         mirrord-up.yaml: `inherit` uses each entry's own copy mode, `off` runs against the \
         source databases."
    ))]
    ModeCopyModeUnsupported { service: Arc<str>, mode: Arc<str> },

    /// Services that share a DB branch ask for it with different copy modes. The branch is
    /// created once, so all but one would fail when they attach to it.
    #[error("{0}")]
    #[diagnostic(help(
        "Services started under one key share the branch, so give them the same copy mode (e.g. \
         the same `db_branching`), or start them under different keys."
    ))]
    BranchCopyModeConflict(CopyModeConflict),

    /// The copy mode of a mode's `db_branching` line is missing from an entry's
    /// `copy.allowedModes`. The message comes from the operator and names the entry.
    #[error("{service}: {message}")]
    #[diagnostic(help(
        "Change `db_branching` for mode `{mode}` in mirrord-up.yaml (`inherit` uses each entry's \
         own copy mode), or ask the MirrordSplitConfig owner to add the mode to the entry's \
         `copy.allowedModes`."
    ))]
    ModeCopyModeNotAllowed {
        service: Arc<str>,
        mode: Arc<str>,
        message: String,
    },

    /// The operator of a task-driven service can't be used to watch for its tasks: it is
    /// missing, or can't select tasks by their tags. Shown as a session would show it, prefixed
    /// with the service.
    #[error("{service}: {error}")]
    #[diagnostic(forward(error))]
    TaskWatchSetup {
        service: Arc<str>,
        error: Box<CliError>,
    },

    /// The operator-hosted sessions-manager didn't accept the watch for a task-driven service's
    /// tasks. When it refused the filters, the message names the one it refused.
    #[error("{service}: failed to watch for the tasks that match the service's target filters")]
    TaskWatch {
        service: Arc<str>,
        #[source]
        error: Box<SessionsManagerClientError>,
    },

    #[error("failed to acquire OS username for key")]
    #[diagnostic(help(
        "The username is used for automatically generating a session key. Please provide a session key manually or ensure your OS user has a valid username."
    ))]
    UsernameFetch(whoami::Error),

    #[error("failed to write the `mirrord up list` JSON output")]
    ListOutput(#[source] serde_json::Error),

    /// The selected operator login can't be used (expired, or the login store is unreadable), or
    /// its client can't be built. Shown as `mirrord exec` would show it, with the command to fix
    /// it.
    #[error(transparent)]
    #[diagnostic(transparent)]
    Login(Box<CliError>),

    /// A service's config can't run under the selected operator login, e.g. it sets
    /// `operator: false`. Found before any service starts, prefixed with the service.
    #[error("{service}: {error}")]
    #[diagnostic(forward(error))]
    ServiceUnderLogin {
        service: Arc<str>,
        error: Box<CliError>,
    },
}

/// The `mirrord up` command handler.
#[mirrord_macros::boxed_future]
pub(crate) async fn up_command(
    args: UpArgs,
    watch: drain::Watch,
    user_data: &UserData,
) -> Result<(), UpCliError> {
    if let Some(UpSubcommand::Init { output }) = args.command {
        let context = GlobalConfig::load().await.kube_context().map(str::to_owned);
        return Ok(run_wizard(output, context).await?);
    }

    // No analytics: IDE extensions list on every refresh, and no session starts.
    if let Some(UpSubcommand::List { format }) = args.command {
        return list_services(&args, format).await;
    }

    // We don't yet know whether the user has opted out of telemetry,
    // that's stored in the YAML we haven't loaded. Default to enabled
    // so a config-load failure still surfaces as a
    // `config_validation` event; downgrade once the config is read.
    let mut analytics = AnalyticsReporter::for_up_event(true, watch, user_data.machine_id());

    let printer = Printer::new(args.output.into());
    let result = normalize_cancellation(run_up(args, &mut analytics, &printer).await);
    printer.finished(result.as_ref().err().map(|error| error as &dyn Diagnostic));

    record_outcome(&result, analytics.get_mut());
    result
}

/// The session key: `-k`, else the OS username.
fn session_key(key: Option<String>) -> Result<EnvKey, UpCliError> {
    Ok(match key {
        Some(key) => EnvKey::Provided(key),
        None => EnvKey::Generated(whoami::username().map_err(UpCliError::UsernameFetch)?),
    })
}

fn load_config(args: &UpArgs, key: &EnvKey) -> Result<UpConfig, UpCliError> {
    match load_up_config(&args.config_file, key) {
        Ok(cfg) => Ok(cfg),
        Err(UpError::Io(err)) if err.kind() == ErrorKind::NotFound => {
            Err(UpCliError::ConfigNotFound)
        }
        Err(other_error) => Err(other_error.into()),
    }
}

/// `mirrord up list`: prints every service as `mirrord up` would run it, for people or, with
/// `--format json`, for IDE extensions.
///
/// Stays offline: it reads the up file, the global config and the login store, and touches no
/// cluster. The kube context falls back on the global config's, as a run's does, so each listed
/// context is the one the run would use. Under an operator login, the operator is listed instead,
/// since a run uses no kube context then.
async fn list_services(args: &UpArgs, format: UpListFormat) -> Result<(), UpCliError> {
    let key = session_key(args.key.clone())?;
    let mut up_config = load_config(args, &key)?;
    up_config.default_context(GlobalConfig::load().await.kube_context().map(Arc::from));
    if let Some(mode) = &args.mode {
        up_config.override_mode(mode).map_err(UpError::from)?;
    }

    let mut listing = UpListing::new(&up_config, &args.config_file, &key, args.context.clone())?;
    // An expired or unreadable login is reported by the run itself; the listing shows what it
    // can rather than failing the IDE's refresh.
    if let Ok(Some(login)) = AuthStore::active_operator_login().await {
        listing = listing.through_operator_login(login.host());
    }
    match format {
        UpListFormat::Pretty => print!("{}", listing.render()),
        UpListFormat::Json => {
            let json = serde_json::to_string(&listing).map_err(UpCliError::ListOutput)?;
            println!("{json}");
        }
    }
    Ok(())
}

async fn run_up(
    args: UpArgs,
    analytics: &mut AnalyticsReporter,
    printer: &Printer,
) -> Result<(), UpCliError> {
    let key = session_key(args.key.clone())?;
    let mut up_config = load_config(&args, &key)?;
    // Before anything else can fail, so `common.telemetry: false` holds for every failure after
    // the config is read.
    analytics.enabled = up_config.telemetry_enabled();

    // Read once, before anything is looked up or started: an expired login stops the run here
    // with one message, instead of once per service.
    let login = AuthStore::active_operator_login()
        .await
        .map_err(|error| UpCliError::Login(Box::new(error.into())))?;
    let (login, source) = match login {
        Some(login) => match login::workload_source(&up_config, &login).await? {
            Some(source) => (Some(login), source),
            None => (None, WorkloadSource::Kubeconfig),
        },
        None => (None, WorkloadSource::Kubeconfig),
    };

    let global = GlobalConfig::load().await;
    // A global `kube_context` is a default the login makes meaningless, as in `mirrord exec`, so
    // it is not applied under a login and nothing warns about it.
    if login.is_none() {
        up_config.default_context(global.kube_context().map(Arc::from));
    }

    (&up_config).collect_analytics(analytics.get_mut());
    analytics
        .get_mut()
        .add("num_selected_services", args.services.len());
    // After the analytics, which report what the up file sets. The sessions apply the global
    // `operator`, and require the operator under a login, so the checks before they start must
    // see the same, for example `target.tag_filter` needing `operator: true`.
    up_config.default_operator(global.operator());
    if login.is_some() {
        up_config.default_operator(Some(true));
    }

    up_config
        .select_services(&args.services, &args.debug)
        .map_err(UpError::from)?;

    analytics
        .get_mut()
        .add("mode_override", args.mode.is_some());
    if let Some(mode) = &args.mode {
        up_config.override_mode(mode).map_err(UpError::from)?;
    }

    #[cfg(target_os = "windows")]
    up_config
        .validate_windows(std::env::var_os(crate::ci::MIRRORD_CI_API_KEY).is_some())
        .map_err(UpError::from)?;

    analytics.get_mut().add("has_custom_key", key.is_provided());

    // Generated once per invocation and propagated to every child session so
    // their `client_session_v1` events can be joined back to this event.
    let correlation_id = Uuid::new_v4();
    analytics.get_mut().add("correlation_id", correlation_id);

    let ready = ReadyTracker::default();

    let start_ui = match &login {
        // The local UI reads the cluster through the kubeconfig, which the login replaces.
        Some(login) if !args.no_ui => {
            printer.note(
                None,
                &format!(
                    "The local UI is not started while logged in to {}, since it reads the \
                     kubeconfig.",
                    login.host()
                ),
            );
            false
        }
        _ => !args.no_ui,
    };
    analytics.get_mut().add("ui_enabled", start_ui);
    if start_ui {
        tokio::spawn(async move {
            match ui_command(
                UiCommonArgs {
                    config_file: None,
                    port: UI_DEFAULT_PORT,
                    no_browser: true,
                },
                None,
                "/",
            )
            .await
            {
                Ok(_) => {
                    tracing::info!("spawned `mirrord ui` command");
                }
                Err(err) => {
                    tracing::warn!(?err, "failed to start local UI");
                }
            }
        });
    }

    // IDEs run `up` without a terminal on stdin. A prompt then waits on a console no one sees, or
    // fails as "not a TTY" when there's none, so a missing target fails at once instead. JSON
    // output never prompts either: its reader is a program, and a prompt would print text.
    let interactive = std::io::stdin().is_terminal() && printer.can_prompt();
    let mut services = mirrord_up::resolve_services(
        up_config,
        &args.config_file,
        args.context,
        &key,
        interactive,
        &source,
        printer,
    )
    .await?;
    match &login {
        Some(login) => {
            for warning in login::fit_services_to_login(&mut services, login, global.operator())? {
                printer.note(None, &warning);
            }
        }
        None => pin_kube_contexts(&mut services),
    }
    let mut operators = checks::usable_operators(&services).await?;
    checks::check_queue_splits(&services, &operators, printer)?;
    let requesting = checks::check_db_branches(&mut services, &mut operators, printer).await?;
    let modes = services
        .iter()
        .map(|service| (service.service_name.clone(), service.mode.clone()))
        .collect::<Vec<_>>();

    let login_url = login.as_ref().map(|login| login.url.clone());
    let watches = open_task_watches(&services, login_url.as_deref(), analytics).await?;

    let registration = SupervisorRegistration::register(&args.config_file, &key).await?;
    let result = mirrord_up::launch(
        services,
        correlation_id,
        &args.debug,
        ready.clone(),
        watches,
        printer.clone(),
    )
    .await;

    if let Err(error) = registration.unregister().await {
        printer.note(
            None,
            &format!("Failed to unregister the mirrord up supervisor: {error}"),
        );
    }

    analytics.get_mut().add(
        "services",
        service_analytics(&modes, &requesting, &ready.db_branches()),
    );

    // Recorded whenever all sessions reached readiness, even if `run` then
    // failed, left absent otherwise (e.g. a session crashed before startup).
    if let Some(elapsed) = ready.time_to_ready() {
        analytics
            .get_mut()
            .add("time_to_ready_seconds", elapsed.as_secs());
    }

    Ok(result?)
}

/// Sets each service's `kube_context` to the context its kubeconfig selects now, when the config
/// sets none.
///
/// Every session and reconnect reads the kubeconfig again, and so do the sessions of tasks
/// matched later. Without this, switching the current context while `mirrord up` runs would
/// move them to another cluster without a word. A kubeconfig that can't be read is left for the
/// session to report.
fn pin_kube_contexts(services: &mut [SubprocessCfg]) {
    for service in services {
        let config = &mut service.config;
        if config.kube_context.is_some() {
            continue;
        }
        if let Ok(Some(context)) = resolve_kube_context(config.kubeconfig.as_deref(), None) {
            config.kube_context = Some(context);
        }
    }
}

/// Opens the watch for the tasks of every task-driven service, each under a sessions-manager
/// session of its own, before any service starts. An operator that can't select tasks by their
/// tags, or that refuses a service's filters, stops the run.
///
/// `login_url` is the operator login the run started under, `None` for the kubeconfig.
async fn open_task_watches(
    services: &[SubprocessCfg],
    login_url: Option<&str>,
    analytics: &mut AnalyticsReporter,
) -> Result<HashMap<Arc<str>, TaskWatch>, UpCliError> {
    let mut watches = HashMap::new();
    for service in services.iter().filter(|service| service.task_driven) {
        let watch = open_task_watch(service, login_url, analytics).await?;
        watches.insert(service.service_name.clone(), watch);
    }
    Ok(watches)
}

async fn open_task_watch(
    service: &SubprocessCfg,
    login_url: Option<&str>,
    analytics: &mut AnalyticsReporter,
) -> Result<TaskWatch, UpCliError> {
    let config = &service.config;
    let Some(Target::Serverless(target)) = &config.target.path else {
        unreachable!("`resolve_services` accepts filters only on a serverless target");
    };
    let setup_error = |error: CliError| UpCliError::TaskWatchSetup {
        service: service.service_name.clone(),
        error: Box::new(error),
    };
    // Requires the operator to select tasks, since the config holds the filters.
    operator_sessions_manager_client(config, &NullProgress, analytics)
        .await
        .map_err(setup_error)?;
    let scope = serverless_scope(config, target).map_err(setup_error)?;
    let session_id = Uuid::new_v4().to_string();
    let selector = AgentSelector {
        tag_filter: config.target.tag_filter.clone(),
        jq_filter: config.target.jq_filter.clone(),
    };
    let transport = login_transport(config, login_url);
    let watcher = TaskWatcher::open(
        transport.clone(),
        scope.clone(),
        session_id.clone(),
        selector,
        service.replace_task,
    )
    .await
    .map_err(|error| UpCliError::TaskWatch {
        service: service.service_name.clone(),
        error: Box::new(error),
    })?;
    let owners = service
        .replace_task
        .then(|| TaskOwners::new(transport, scope, session_id.clone()));

    Ok(TaskWatch {
        tasks: watcher.into_stream().boxed(),
        owners,
    })
}

/// A transport to the operator that builds its client again for every request, as the intproxy
/// does when it reconnects. Under `login_url`, each client reads that login from the store, so a
/// watch or an owner connection that reconnects after its token expired uses the token of a later
/// `mirrord login`. A client that can't be built for about 70 s ends the request: for the watch,
/// that ends the run.
fn login_transport(config: &LayerConfig, login_url: Option<&str>) -> OperatorTransport {
    let config = Arc::new(config.clone());
    let login_url = login_url.map(Arc::<str>::from);
    OperatorTransport::rebuilding(move || {
        let config = config.clone();
        let login_url = login_url.clone();
        async move {
            OperatorApi::serverless_sessions_manager_client(&config, login_url.as_deref()).await
        }
    })
}

/// One entry per service, in no particular order and without names: its mode (`custom` for one
/// defined under `modes`, whose name is the user's), whether it requested
/// DB branching, and whether its session created a branch, attached to an existing one, and shares
/// one with another service of the run.
fn service_analytics(
    modes: &[(Arc<str>, Arc<str>)],
    requesting: &[Arc<str>],
    db_branches: &HashMap<Arc<str>, Vec<UpSessionDbBranch>>,
) -> Vec<AnalyticValue> {
    // Branch names are unique within a cluster only.
    let mut users: HashMap<(&str, &str), usize> = HashMap::new();
    for branch in db_branches.values().flatten() {
        *users
            .entry((branch.cluster.as_str(), branch.name.as_str()))
            .or_default() += 1;
    }

    modes
        .iter()
        .map(|(name, mode)| {
            let branches = db_branches.get(name).map(Vec::as_slice).unwrap_or_default();
            let mut service = Analytics::default();
            let mode = ServiceMode::from_name(mode).map_or("custom", <&str>::from);
            service.add("mode", SanitizedString::new_plaintext(mode));
            service.add("db_branching_requested", requesting.contains(name));
            service.add(
                "db_branch_created",
                branches.iter().any(|branch| branch.created),
            );
            service.add(
                "db_branch_attached",
                branches.iter().any(|branch| branch.created.not()),
            );
            service.add(
                "db_branch_shared",
                branches.iter().any(|branch| {
                    users
                        .get(&(branch.cluster.as_str(), branch.name.as_str()))
                        .copied()
                        .unwrap_or_default()
                        > 1
                }),
            );
            service.into()
        })
        .collect()
}

/// Boxes, so callers can use `?` on an [`InitError`].
impl From<InitError> for UpCliError {
    fn from(error: InitError) -> Self {
        Self::Init(Box::new(error))
    }
}

/// Coarse bucket assigned to a failed `mirrord up` invocation for analytics.
#[derive(Debug, Clone, Copy)]
#[repr(u32)]
enum ErrorCategory {
    ConfigValidation = 1,
    ServiceCrash = 2,
    InternalError = 3,
    PreCommandFailed = 4,
    ServiceStartFailed = 5,
    DbBranching = 6,
}

impl From<&UpCliError> for ErrorCategory {
    fn from(err: &UpCliError) -> Self {
        match err {
            UpCliError::ConfigNotFound
            | UpCliError::UsernameFetch(_)
            | UpCliError::Up(UpError::Parse(_))
            | UpCliError::Up(UpError::InvalidRunDirectory { .. })
            | UpCliError::Up(UpError::ContainerRunDirectory { .. })
            | UpCliError::Up(UpError::Select(_))
            | UpCliError::Up(UpError::Validation(_))
            | UpCliError::Up(UpError::ConfigPatch(_))
            | UpCliError::Up(UpError::Tera(_))
            | UpCliError::Up(UpError::Mode(_))
            | UpCliError::Up(UpError::BuiltinModeName(_))
            | UpCliError::Up(UpError::UnknownMode(_))
            | UpCliError::Up(UpError::NoInferredTarget { .. })
            | UpCliError::Up(UpError::TaskDrivenContainer { .. })
            | UpCliError::Up(UpError::TaskSelector { .. })
            | UpCliError::Up(UpError::ReplaceWithoutSelector { .. })
            | UpCliError::Up(UpError::TaskDrivenTarget { .. })
            | UpCliError::Up(UpError::TaskDrivenPreview { .. })
            | UpCliError::Up(UpError::WindowsUnsupported(_)) => Self::ConfigValidation,
            // The operator refused the filters.
            UpCliError::TaskWatch { error, .. }
                if matches!(
                    error.as_ref(),
                    SessionsManagerClientError::SubscriptionRefused(_)
                ) =>
            {
                Self::ConfigValidation
            }
            UpCliError::Up(UpError::ServiceCrashed { .. }) => Self::ServiceCrash,
            UpCliError::Up(UpError::ServiceFailedToStart { .. }) => Self::ServiceStartFailed,
            UpCliError::DbBranches { .. }
            | UpCliError::ModeDbBranchesUnservable { .. }
            | UpCliError::ModeCopyModeUnsupported { .. }
            | UpCliError::BranchCopyModeConflict { .. }
            | UpCliError::ModeCopyModeNotAllowed { .. } => Self::DbBranching,
            UpCliError::ModeQueuesNoOperator { .. }
            | UpCliError::ModeQueuesUnsupported { .. }
            | UpCliError::Login(_)
            | UpCliError::ServiceUnderLogin { .. } => Self::ConfigValidation,
            UpCliError::Up(UpError::PreCommandFailed { .. })
            | UpCliError::Up(UpError::PreCommandSpawn { .. }) => Self::PreCommandFailed,
            UpCliError::Up(UpError::Io(_))
            | UpCliError::Up(UpError::DiagnosticPort { .. })
            | UpCliError::Up(UpError::Panic(_))
            | UpCliError::Up(UpError::Kube(_))
            | UpCliError::Up(UpError::OperatorTargets { .. })
            | UpCliError::Up(UpError::OperatorTargetsForbidden { .. })
            | UpCliError::Up(UpError::Inquire(_))
            | UpCliError::Up(UpError::Exited)
            | UpCliError::Up(UpError::NoWorkloads(_))
            | UpCliError::Up(UpError::YamlPatch(_))
            | UpCliError::Up(UpError::YamlQuery(_))
            | UpCliError::Up(UpError::TaskWatch { .. })
            | UpCliError::TaskWatch { .. }
            | UpCliError::TaskWatchSetup { .. }
            | UpCliError::Init(_)
            | UpCliError::SessionDirectory(_)
            | UpCliError::Registration(_)
            | UpCliError::ListOutput(_) => Self::InternalError,
        }
    }
}

fn normalize_cancellation(result: Result<(), UpCliError>) -> Result<(), UpCliError> {
    match result {
        Err(UpCliError::Up(error)) if error.is_user_cancelled() => Ok(()),
        result => result,
    }
}

fn record_outcome(result: &Result<(), UpCliError>, analytics: &mut Analytics) {
    analytics.add("success", result.is_ok());
    if let Err(err) = result {
        analytics.add("error_category", ErrorCategory::from(err) as u32);
    }
}

#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests {
    use std::{
        path::{Path, PathBuf},
        process::ExitStatus,
        str::FromStr,
    };

    use mirrord_config::target::TargetType;
    use mirrord_up::{
        IncompatibleTarget, OutputFormat, SelectError, ServiceMode, TargetValidationError,
    };
    use tokio::sync::Mutex;

    use super::*;
    use crate::tls_test_server::self_signed_https_server;

    /// The services of the up file `yaml` as `mirrord up` assembles them. Every target is named,
    /// so nothing is looked up in a cluster.
    pub(super) async fn assemble(yaml: &str) -> Vec<SubprocessCfg> {
        let directory = tempfile::tempdir().expect("create a temp dir");
        let path = directory.path().join("mirrord-up.yaml");
        std::fs::write(&path, yaml).expect("write the up file");
        let key = EnvKey::Provided("key".to_owned());
        let config = mirrord_up::load_up_config(&path, &key).expect("load the up file");
        let interactive = false;
        let printer = Printer::new(OutputFormat::Text);
        mirrord_up::resolve_services(
            config,
            &path,
            None,
            &key,
            interactive,
            &WorkloadSource::Kubeconfig,
            &printer,
        )
        .await
        .expect("assemble the services")
    }

    /// A service without a context gets the current context of its own kubeconfig, and one that
    /// sets a context keeps it, so that a later switch of the current context moves no session.
    #[tokio::test]
    async fn services_keep_the_context_that_is_current_at_startup() {
        let directory = tempfile::tempdir().expect("create a temp dir");
        let kubeconfig = |name: &str, context: &str| {
            let path = directory.path().join(name);
            std::fs::write(
                &path,
                format!("apiVersion: v1\nkind: Config\ncurrent-context: {context}\n"),
            )
            .expect("write a kubeconfig");
            path.to_string_lossy().into_owned()
        };
        let main = kubeconfig("main", "staging");
        let other = kubeconfig("other", "production");
        let mut services = assemble(&format!(
            r#"
            services:
              api:
                target: {{ path: deployment/api }}
                run: {{ command: [echo] }}
                config_patch:
                  kubeconfig: {main}
              worker:
                target: {{ path: deployment/worker }}
                run: {{ command: [echo] }}
                config_patch:
                  kubeconfig: {other}
              pinned:
                target: {{ path: deployment/pinned }}
                run: {{ command: [echo] }}
                config_patch:
                  kubeconfig: {main}
                  kube_context: dev
            "#
        ))
        .await;

        pin_kube_contexts(&mut services);

        let contexts = services
            .iter()
            .map(|service| {
                (
                    &*service.service_name,
                    service.config.kube_context.as_deref(),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(
            contexts,
            [
                ("api", Some("staging")),
                ("pinned", Some("dev")),
                ("worker", Some("production")),
            ]
            .into()
        );
    }

    /// Starts an API server with a self-signed certificate that lists one available
    /// `deployment/api` and nothing else, and returns a kubeconfig whose `self-signed` context
    /// points at it with nothing that trusts the certificate. Its current context points at a
    /// closed port, so only a lookup that takes the context from the service reaches the server.
    async fn self_signed_api_server(directory: &Path) -> PathBuf {
        let address = self_signed_https_server(|path| {
            let items = if path.ends_with("/deployments") {
                r#"[{"metadata":{"name":"api"},"status":{"availableReplicas":1}}]"#
            } else {
                "[]"
            };
            format!(r#"{{"apiVersion":"v1","kind":"List","metadata":{{}},"items":{items}}}"#)
        })
        .await;

        let kubeconfig = directory.join("kubeconfig");
        std::fs::write(
            &kubeconfig,
            format!(
                "apiVersion: v1
kind: Config
clusters:
- name: self-signed
  cluster:
    server: https://{address}
- name: closed
  cluster:
    server: https://127.0.0.1:1
users:
- name: dev
  user:
    token: dev-token
contexts:
- name: self-signed
  context:
    cluster: self-signed
    user: dev
- name: closed
  context:
    cluster: closed
    user: dev
current-context: closed
"
            ),
        )
        .expect("write a kubeconfig");
        kubeconfig
    }

    /// Held by each case of [`kubeconfig_lookup_connects_as_the_services_session`] while it sets
    /// `MIRRORD_ACCEPT_INVALID_CERTIFICATES` and reads it back through `mirrord up`.
    static ACCEPT_INVALID_CERTIFICATES_ENV: Mutex<()> = Mutex::const_new(());

    /// A service without `target.path` is looked up through the kubeconfig the way its own
    /// session connects: the kubeconfig and kube context its `config_patch` names, and the
    /// certificate setting of `common` and the environment, overridden by the `config_patch`.
    /// Against an API server with a self-signed certificate, only a service whose setting accepts
    /// it finds its workload; the others fail the run on the certificate, as their sessions
    /// would.
    #[rstest::rstest]
    #[case::accepted_by_the_config_patch_only(None, None, Some(true), true)]
    #[case::accepted_by_the_environment(Some(true), None, None, true)]
    #[case::verified_with_no_setting(None, None, None, false)]
    #[case::verified_when_the_config_patch_overrides_common(None, Some(true), Some(false), false)]
    #[tokio::test]
    async fn kubeconfig_lookup_connects_as_the_services_session(
        #[case] environment: Option<bool>,
        #[case] common: Option<bool>,
        #[case] config_patch: Option<bool>,
        #[case] found: bool,
    ) {
        // The cases take turns on the variable, also under a plain `cargo test`, which runs
        // them as threads of one process.
        let _environment = ACCEPT_INVALID_CERTIFICATES_ENV.lock().await;
        let directory = tempfile::tempdir().expect("create a temp dir");
        let kubeconfig = self_signed_api_server(directory.path()).await;
        // SAFETY: `cargo xtask test-ut` runs the tests with nextest, which gives each test its
        // own process, so no other thread reads the environment meanwhile. The variable is set
        // or removed in every case, so the shell's value never decides one.
        unsafe {
            match environment {
                Some(accept) => {
                    std::env::set_var("MIRRORD_ACCEPT_INVALID_CERTIFICATES", accept.to_string())
                }
                None => std::env::remove_var("MIRRORD_ACCEPT_INVALID_CERTIFICATES"),
            }
        }

        let common = common
            .map(|accept| format!("common: {{ accept_invalid_certificates: {accept} }}"))
            .unwrap_or_default();
        let accept = config_patch
            .map(|accept| format!("accept_invalid_certificates: {accept}"))
            .unwrap_or_default();
        // A JSON string is a YAML string, whatever characters the temp path holds.
        let kubeconfig = serde_json::to_string(&kubeconfig).expect("a path serializes");
        let path = directory.path().join("mirrord-up.yaml");
        std::fs::write(
            &path,
            format!(
                "{common}
services:
  api:
    run: {{ command: [echo] }}
    config_patch:
      kubeconfig: {kubeconfig}
      kube_context: self-signed
      {accept}
"
            ),
        )
        .expect("write the up file");
        let key = EnvKey::Provided("key".to_owned());
        let config = mirrord_up::load_up_config(&path, &key).expect("load the up file");

        let resolved = mirrord_up::resolve_services(
            config,
            &path,
            None,
            &key,
            false,
            &WorkloadSource::Kubeconfig,
            &Printer::new(OutputFormat::Text),
        )
        .await;

        match resolved {
            Ok(services) => {
                assert!(found, "the lookup accepted a certificate it should reject");
                assert_eq!(
                    services[0].config.target.path,
                    Some(Target::from_str("deployment/api").expect("a valid target path"))
                );
            }
            // The certificate error only shows in the `Debug` form of the boxed connect error.
            Err(error) if !found && format!("{error:?}").contains("InvalidCertificate") => {}
            Err(error) => panic!("unexpected lookup failure: {error:?}"),
        }
    }

    fn category(err: UpCliError) -> serde_json::Value {
        let mut analytics = Analytics::default();
        record_outcome(&Err(err), &mut analytics);
        serde_json::to_value(&analytics).unwrap()
    }

    #[test]
    fn success_records_no_category() {
        let mut analytics = Analytics::default();
        record_outcome(&Ok(()), &mut analytics);
        let value = serde_json::to_value(&analytics).unwrap();
        assert_eq!(value["success"], true);
        assert!(value.get("error_category").is_none());
    }

    #[test]
    fn wizard_exit_records_success_without_error_category() {
        let result = normalize_cancellation(Err(UpCliError::Up(UpError::Exited)));
        assert!(result.is_ok());
        let mut analytics = Analytics::default();
        record_outcome(&result, &mut analytics);
        let value = serde_json::to_value(&analytics).unwrap();
        assert_eq!(value["success"], true);
        assert!(value.get("error_category").is_none());
    }

    #[test]
    fn cancellation_normalization_preserves_failures() {
        assert!(matches!(
            normalize_cancellation(Err(UpCliError::ConfigNotFound)),
            Err(UpCliError::ConfigNotFound)
        ));
    }

    #[test]
    fn config_not_found_buckets_as_config_validation() {
        let v = category(UpCliError::ConfigNotFound);
        assert_eq!(v["success"], false);
        assert_eq!(v["error_category"], ErrorCategory::ConfigValidation as u32);
    }

    #[test]
    fn up_errors_keep_their_help() {
        let error = UpCliError::Up(UpError::Select(SelectError::UnknownServices {
            unknown: vec!["nope".to_owned()],
            available: vec!["api".to_owned()],
        }));

        let help = error.help().map(|help| help.to_string());
        assert_eq!(
            help.as_deref(),
            Some("Available services: api"),
            "`UpCliError::Up` must forward the wrapped error's help"
        );
    }

    #[test]
    fn parse_error_buckets_as_config_validation() {
        let parse_err: serde_saphyr::Error =
            serde_saphyr::from_str::<i32>("not a number").unwrap_err();
        let v = category(UpCliError::Up(UpError::Parse(parse_err)));
        assert_eq!(v["error_category"], ErrorCategory::ConfigValidation as u32);
    }

    #[test]
    fn mode_error_buckets_as_config_validation() {
        let v = category(UpCliError::Up(UpError::Mode(vec![
            TargetValidationError::IncompatibleTargets(vec![IncompatibleTarget {
                service: "svc".into(),
                mode: ServiceMode::Replace.into(),
                incoming: ServiceMode::Replace,
                target_type: TargetType::Targetless,
            }]),
        ])));
        assert_eq!(v["error_category"], ErrorCategory::ConfigValidation as u32);
    }

    #[test]
    fn service_crash_buckets_as_service_crash() {
        let v = category(UpCliError::Up(UpError::ServiceCrashed {
            name: "svc".into(),
            status: ExitStatus::default(),
        }));
        assert_eq!(v["error_category"], ErrorCategory::ServiceCrash as u32);
    }

    #[test]
    fn io_error_buckets_as_internal_error() {
        let io = std::io::Error::other("boom");
        let v = category(UpCliError::Up(UpError::Io(io)));
        assert_eq!(v["error_category"], ErrorCategory::InternalError as u32);
    }
}
