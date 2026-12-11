//! Implementation of the `mirrord up` command, which runs multiple mirrord sessions
//! from a single configuration file.

#![warn(clippy::indexing_slicing)]
#![deny(unused_crate_dependencies)]
#![deny(missing_docs)]

use std::{
    borrow::Cow,
    collections::{HashMap, hash_map::Entry},
    fmt::Write,
    ops::Not,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    str::FromStr,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

pub use config::{
    AutoscaleOrigin, BuiltinModeName, COMMON_LAYER_PATHS, CommonConfig, ConfigPatchError,
    DbBranching, IncompatibleTarget, ModeConfig, PrepareConfig, PreviewImageError,
    PreviewImageSource, PreviewImages, PreviewRun, QueueSplitMode, RequestOrigin, RunConfig,
    RunType, SERVICE_LAYER_PATHS, SelectError, ServiceConfig, ServiceError, ServiceMode,
    SkipReason, SubprocessCfg, SyncConfig, SyncEntry, SyncRestart, SyncRunConfig,
    TargetValidationError, UnknownMode, UpConfig, WindowsSupportError, preview_image_env,
};
use config::{ResolvedTarget, SessionKind, SpecifiedTarget, UnresolvedTarget, validate_targets};
use futures::{TryStreamExt, stream::BoxStream};
use http::StatusCode;
pub use init::{
    InitError, PickedService, PickedWorkload, RenderError, SkeletonError, detect_ports,
    list_workloads_for_mode, render_skeleton, run_wizard, service_name_for,
};
use inquire::{Confirm, Select};
use itertools::Itertools;
use k8s_openapi::api::core::v1::Namespace;
pub use list::{LISTING_VERSION, UpListing};
use miette::Diagnostic;
use mirrord_analytics::{MIRRORD_UP_CORRELATION_ID_ENV, UpSessionDbBranch};
use mirrord_command::resolve_tokio_command;
use mirrord_config::{
    LayerConfig, MIRRORD_DEBUG_DOTNET_PORT, MIRRORD_DEBUG_HOLD,
    config::{ConfigContext, ConfigError, EnvKey},
    target::{Target, TargetType, serverless::ServerlessTarget},
    util::GIT_BRANCH,
};
use mirrord_debug_hold::{
    env::{self, dotnet_ports},
    runtime::dotnet::DiagnosticPort,
};
use mirrord_kube::{
    api::kubernetes::{create_kube_config, seeker::KubeResourceSeeker},
    error::KubeApiError,
    shared_credentials::FILE_OPTION,
};
use mirrord_progress::{LineMode, MIRRORD_PROGRESS_ENV};
use mirrord_sessions_manager_client::{ReplicaId, SessionsManagerClientError, TaskEvent};
use serde_saphyr::{DefaultMessageFormatter, MessageFormatter};
use tera::Tera;
use thiserror::Error;
use tokio::{process::Command, task::JoinError};
use uuid::Uuid;
use yamlpatch::{Op, Patch, apply_yaml_patches};
use yamlpath::{Document, route};

pub use workloads::{OperatorTargets, WorkloadSource};

pub use crate::output::{OutputFormat, Printer, SESSION_OUTPUT_ENV, SESSION_OUTPUT_JSON};
use crate::{kube_context::UpKubeContext, workloads::Lister};

mod config;
mod init;
mod kube_context;
mod list;
mod output;
mod owner;
mod process;
mod workloads;

pub use owner::TaskOwners;

/// Shared slot that [`launch`] fills with what the child sessions report while starting: the
/// time it took for **all** of them to become ready, measured from process spawn, and the
/// branch databases each one uses.
///
/// The caller constructs one, passes a clone to [`launch`], and reads it afterwards (the values
/// are captured even if `launch` later returns an error, as long as they were reported first).
#[derive(Clone, Default)]
pub struct ReadyTracker {
    elapsed: Arc<OnceLock<Duration>>,
    db_branches: Arc<Mutex<HashMap<Arc<str>, Vec<UpSessionDbBranch>>>>,
}

impl ReadyTracker {
    /// The time from spawn until every session became ready, if that happened.
    pub fn time_to_ready(&self) -> Option<Duration> {
        self.elapsed.get().copied()
    }

    /// The branch databases each service's session reported, by service name. A service
    /// missing here reported none.
    pub fn db_branches(&self) -> HashMap<Arc<str>, Vec<UpSessionDbBranch>> {
        self.db_branches
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn record_db_branches(&self, service: Arc<str>, branches: Vec<UpSessionDbBranch>) {
        self.db_branches
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(service, branches);
    }
}

/// Environment variable used to pass the resolved configuration to child mirrord processes.
pub const RESOLVED_CONFIG_ENV: &str = "MIRRORD_UP_RESOLVED_CONFIG";

/// Environment variable holding the name of the service a `mirrord up` session runs, so the
/// session can name the service on the branch databases it creates.
pub const SERVICE_NAME_ENV: &str = "MIRRORD_UP_SERVICE";

/// Environment variable set on the session of a task-driven service's task, asking `mirrord exec`
/// to append the task's arguments to the command it runs.
pub const APPEND_REMOTE_ARGV_ENV: &str = "MIRRORD_UP_APPEND_REMOTE_ARGV";

/// The watch for a task-driven service's tasks, which the caller of [`launch`] opened.
pub struct TaskWatch {
    /// What the watch reports. Ends only after an error.
    pub tasks: BoxStream<'static, Result<TaskEvent, SessionsManagerClientError>>,
    /// Set when the service replaces its tasks (`replace_task`): how `mirrord up` reaches them to
    /// report each local process's exit code.
    pub owners: Option<TaskOwners>,
}

/// Errors produced by `mirrord up` command.
#[derive(Debug, Error, Diagnostic)]
pub enum UpError {
    /// IO error.
    #[error(transparent)]
    Io(#[from] std::io::Error),

    /// Failed to parse the mirrord-up YAML configuration.
    ///
    /// The message already renders the parse error with its snippet, so it is not also a
    /// `source`. Otherwise miette prints the snippet a second time, without the suggestion.
    #[error(
        "failed to parse mirrord-up config: {}",
        .0.render_with_formatter(&SuggestingFormatter)
    )]
    #[diagnostic(help("Check the YAML syntax and field names in your mirrord-up.yaml."))]
    Parse(serde_saphyr::Error),

    /// A service configured a working directory that does not exist.
    #[error("invalid `run.directory` for service `{service}`: `{directory}` is not a directory")]
    InvalidRunDirectory {
        /// Name of the service with the invalid directory.
        service: Arc<str>,
        /// Resolved directory path.
        directory: PathBuf,
    },

    /// A task-driven service runs in a container. Each of its local processes gets its task's
    /// arguments appended to the command, which only `mirrord exec` does.
    #[error(
        "invalid `run.type` for service `{service}`: `target.tag_filter` and `target.jq_filter` \
         are only supported with `type: exec`"
    )]
    TaskDrivenContainer {
        /// Name of the task-driven service.
        service: Arc<str>,
    },

    /// A service sets `replace_task` without a filter to select the tasks it replaces.
    #[error(
        "invalid `replace_task` for service `{service}`: it needs `target.tag_filter` or \
         `target.jq_filter`"
    )]
    #[diagnostic(help(
        "`replace_task` replaces the serverless tasks whose AWS Batch job tags match the \
         target's filters. Set `target.tag_filter` or `target.jq_filter`, or remove \
         `replace_task`."
    ))]
    ReplaceWithoutSelector {
        /// Name of the service.
        service: Arc<str>,
    },

    /// A task-driven service's target filters can't be used as the service is configured.
    #[error("invalid `target` for service `{service}`")]
    TaskSelector {
        /// Name of the task-driven service.
        service: Arc<str>,
        /// What the check refused.
        #[source]
        source: Box<ConfigError>,
    },

    /// A task-driven service's final target, after `config_patch`, can't be watched for tasks.
    /// Its instances each take a replica of their own, so the target can't name one.
    #[error(
        "invalid `target` for service `{service}`: with `target.tag_filter` or `target.jq_filter`, \
         the final target, after `config_patch`, must be a serverless service without a replica, \
         and keep at least one of the filters"
    )]
    TaskDrivenTarget {
        /// Name of the task-driven service.
        service: Arc<str>,
    },

    /// The watch for a task-driven service's tasks failed for good, with an error that
    /// reconnecting can't fix. Like a crash of a service that isn't task-driven, it ends the run
    /// and stops every other service.
    #[error("lost the watch for the tasks of service {name}")]
    TaskWatch {
        /// Name of the task-driven service.
        name: Arc<str>,
        /// Why the watch ended.
        #[source]
        source: Box<SessionsManagerClientError>,
    },

    /// `mirrord preview up` or `mirrord preview sync` was asked to preview a task-driven service,
    /// which has no single task for a preview to run against.
    #[error(
        "service `{service}` can't be previewed: `target.tag_filter` and `target.jq_filter` \
         are only supported with `mirrord up`"
    )]
    TaskDrivenPreview {
        /// Name of the task-driven service.
        service: Arc<str>,
    },

    /// A container service configured an exec-only working directory.
    #[error(
        "invalid `run.directory` for service `{service}`: the field is only supported with `type: exec`"
    )]
    ContainerRunDirectory {
        /// Name of the service with the invalid run configuration.
        service: Arc<str>,
    },

    /// Configuration validation failed.
    #[error("mirrord-up config validation failed: {0}")]
    Validation(#[from] ConfigError),

    /// A per-service config patch did not produce a valid mirrord config.
    #[error(transparent)]
    #[diagnostic(transparent)]
    ConfigPatch(#[from] ConfigPatchError),

    /// The user's service selection couldn't be satisfied.
    #[error(transparent)]
    #[diagnostic(transparent)]
    Select(#[from] SelectError),

    /// A custom mode is defined under a built-in mode's name.
    #[error(transparent)]
    #[diagnostic(transparent)]
    BuiltinModeName(#[from] BuiltinModeName),

    /// A mode is selected that isn't built-in or defined under `modes`.
    #[error(transparent)]
    #[diagnostic(transparent)]
    UnknownMode(#[from] UnknownMode),

    /// One or more services cannot use their resolved targets.
    #[error("target validation failed")]
    Mode(#[related] Vec<TargetValidationError>),

    /// The selected services would delegate to commands unsupported on Windows.
    #[error(transparent)]
    #[diagnostic(transparent)]
    WindowsUnsupported(#[from] WindowsSupportError),

    /// A service's process, launched by its child mirrord session, exited with a non-zero
    /// status.
    #[error("Service {name} crashed with exit status {status}")]
    ServiceCrashed {
        /// Name of the service that crashed.
        name: Arc<str>,
        /// Exit status of the crashed service.
        status: ExitStatus,
    },

    /// A child mirrord session failed before launching the service's process.
    #[error("Service {name} failed to start")]
    ServiceFailedToStart {
        /// Name of the service whose session failed.
        name: Arc<str>,
    },

    /// The `run.pre_command` of the only service left to start exited with a non-zero status.
    #[error("`run.pre_command` of service {name} failed with {status}")]
    PreCommandFailed {
        /// Name of the service whose pre-command failed.
        name: Arc<str>,
        /// Exit status of the pre-command.
        status: ExitStatus,
    },

    /// The .NET diagnostic port of a debugged service could not be created.
    #[error("failed to create the .NET diagnostic port of service {name}")]
    DiagnosticPort {
        /// Name of the debugged service.
        name: Arc<str>,
        /// Why creating the port failed.
        #[source]
        source: mirrord_debug_hold::runtime::dotnet::PortError,
    },

    /// The `run.pre_command` of the only service left to start could not be spawned.
    #[error("failed to start `run.pre_command` of service {name}")]
    PreCommandSpawn {
        /// Name of the service whose pre-command could not be spawned.
        name: Arc<str>,
        /// Why spawning the pre-command failed.
        #[source]
        source: std::io::Error,
    },

    /// A child process handler task panicked.
    #[error("Child process handler task panicked: {0:?}")]
    Panic(JoinError),

    /// Failed to build a Kubernetes client or query the cluster while
    /// resolving service targets.
    #[error("failed to query the cluster: {0}")]
    Kube(#[from] KubeApiError),

    /// An interactive prompt (of `mirrord up init` or of target resolution) failed or was
    /// cancelled.
    #[error("prompt failed: {0}")]
    Inquire(#[from] inquire::InquireError),

    /// The user chose to exit from the target-resolution wizard.
    #[error("exited")]
    Exited,

    /// A service without a `target.path` has no workload named after it, and the command can't
    /// prompt for one.
    #[error("no workload named `{service}` found in namespace `{namespace}`")]
    #[diagnostic(help(
        "Set `target.path` (and `target.namespace` if needed) for the service in mirrord-up.yaml."
    ))]
    NoInferredTarget {
        /// Name of the service whose target couldn't be inferred.
        service: Arc<str>,
        /// Namespace the workload was looked up in.
        namespace: String,
    },

    /// The operator login may not list targets in the namespace a service's workload is looked
    /// up in.
    #[error("your login to {host} may not list targets in namespace \"{namespace}\"")]
    #[diagnostic(help(
        "Ask your mirrord admin for `list` on `targets` in the `operator.metalbear.co` API group \
         in namespace \"{namespace}\", or set `target.path` for the service in mirrord-up.yaml."
    ))]
    OperatorTargetsForbidden {
        /// The operator the login is to.
        host: String,
        /// Namespace the targets were listed in.
        namespace: String,
    },

    /// Listing targets through the operator login failed for another reason than permissions.
    #[error("failed to list targets in namespace \"{namespace}\" through your login to {host}")]
    #[diagnostic(help(
        "The cause is shown above. To run the service without looking its workload up, set \
         `target.path` for it in mirrord-up.yaml."
    ))]
    OperatorTargets {
        /// The operator the login is to.
        host: String,
        /// Namespace the targets were listed in.
        namespace: String,
        /// The failed request.
        #[source]
        source: Box<kube::Error>,
    },

    /// The only namespace that the user can pick has no workload that the user can list.
    #[error("found no workloads that you can list in namespace \"{0}\"")]
    NoWorkloads(String),

    /// Failed to patch the `mirrord-up.yaml` when saving a chosen target.
    #[error("failed to update config file: {0}")]
    YamlPatch(#[from] yamlpatch::Error),

    /// Failed to parse the `mirrord-up.yaml` when saving a chosen target.
    #[error("failed to parse config file for updating: {0}")]
    YamlQuery(#[from] yamlpath::QueryError),

    /// Failed to run templating with Tera.
    #[error("failed to template with tera: {0}")]
    Tera(#[from] tera::Error),
}

impl UpError {
    /// Deliberate wizard cancellation must not be reported as a failed session.
    pub fn is_user_cancelled(&self) -> bool {
        matches!(
            self,
            Self::Exited
                | Self::Inquire(
                    inquire::InquireError::OperationCanceled
                        | inquire::InquireError::OperationInterrupted
                )
        )
    }
}

impl From<serde_saphyr::Error> for UpError {
    fn from(error: serde_saphyr::Error) -> Self {
        Self::Parse(error)
    }
}

/// Formats [`serde_saphyr::Error`]s like [`DefaultMessageFormatter`], but adds the closest allowed
/// name to unknown field and unknown value errors, so that a typo in `mirrord-up.yaml` points to
/// its fix.
struct SuggestingFormatter;

impl MessageFormatter for SuggestingFormatter {
    fn format_message<'a>(&self, error: &'a serde_saphyr::Error) -> Cow<'a, str> {
        let message = DefaultMessageFormatter.format_message(error);

        let closest = match error.without_snippet() {
            serde_saphyr::Error::SerdeUnknownField {
                field: unknown,
                expected,
                ..
            }
            | serde_saphyr::Error::SerdeUnknownVariant {
                variant: unknown,
                expected,
                ..
            } => closest_name(unknown, expected),
            _ => None,
        };

        let Some(closest) = closest else {
            return message;
        };

        let mut message = message.into_owned();
        let _ = write!(message, "; did you mean `{closest}`?");
        message.into()
    }
}

/// The name in `candidates` that `unknown` is most likely a typo of, if one is close enough.
///
/// Used for the "did you mean" hints in `mirrord-up.yaml` parse errors.
fn closest_name<'a>(unknown: &str, candidates: &[&'a str]) -> Option<&'a str> {
    // The allowed names are lowercase. Without this, a value in uppercase like `MIRROR` is too
    // many edits away from `mirror` to get a hint.
    let unknown = unknown.to_lowercase();
    // The same limit as rustc: one edit for each three characters, and at least one.
    let max_distance = unknown.chars().count().max(3) / 3;

    candidates
        .iter()
        .map(|&candidate| (candidate, strsim::osa_distance(&unknown, candidate)))
        .min_by_key(|&(_, distance)| distance)
        .filter(|&(_, distance)| distance <= max_distance)
        .map(|(candidate, _)| candidate)
}

/// Renders the Tera templates (`{{ key }}`, `{{ git_branch }}`) in the raw content of a
/// `mirrord-up.yaml`, producing the YAML that gets deserialized into an [`UpConfig`].
pub fn render_template(content: &str, key: &EnvKey) -> Result<String, tera::Error> {
    let mut tera = Tera::default();
    tera.add_raw_template("main", content)?;

    let mut ctx = tera::Context::new();
    ctx.insert("key", key.as_str());
    if let Some(git_branch) = GIT_BRANCH.as_ref() {
        ctx.insert("git_branch", git_branch);
    }

    tera.render("main", &ctx)
}

fn template(content: &str, key: &EnvKey) -> Result<UpConfig, UpError> {
    let rendered = render_template(content, key)?;
    Ok(serde_saphyr::from_str(&rendered)?)
}

impl UpConfig {
    /// Rejects combinations of settings that deserialize fine but that `mirrord up` cannot run.
    ///
    /// Doesn't look at the filesystem, so it also serves to validate a config that isn't on disk
    /// (e.g. in `mirrord mcp`); [`load_up_config`] runs it before resolving the services' paths.
    pub fn verify(&self) -> Result<(), UpError> {
        self.verify_all().into_iter().next().map_or(Ok(()), Err)
    }

    /// Every reason [`Self::verify`] rejects the config for, so `mirrord mcp` can report them all
    /// at once.
    pub fn verify_all(&self) -> Vec<UpError> {
        let builtin_names = self
            .modes
            .iter()
            .filter(|(name, mode)| {
                ServiceMode::from_name(name).is_some()
                    && (mode.incoming.is_some() || mode.queues.is_some())
            })
            .map(|(name, _)| BuiltinModeName(name.clone()).into());
        // `services` is a `HashMap`, so its entries are sorted here and below: [`Self::verify`]
        // then reports the same first error on every run.
        let unknown_modes = self
            .services
            .values()
            .map(|service| &service.default_mode)
            .sorted()
            .dedup()
            .filter_map(|name| ModeConfig::named(&self.modes, name).err())
            .map(UpError::from);
        let container_directories = self
            .services
            .iter()
            .filter(|(_, service)| {
                service.run.directory.is_some()
                    && matches!(service.run.r#type, config::RunType::Container)
            })
            .map(|(service, _)| service)
            .sorted()
            .map(|service| UpError::ContainerRunDirectory {
                service: service.clone(),
            });
        let task_driven_containers = self
            .services
            .iter()
            .filter(|(_, service)| {
                service.is_task_driven() && matches!(service.run.r#type, config::RunType::Container)
            })
            .map(|(service, _)| service)
            .sorted()
            .map(|service| UpError::TaskDrivenContainer {
                service: service.clone(),
            });
        let replace_without_selector = self
            .services
            .iter()
            .filter(|(_, service)| service.replace_task && service.has_task_selector().not())
            .map(|(service, _)| service)
            .sorted()
            .map(|service| UpError::ReplaceWithoutSelector {
                service: service.clone(),
            });

        builtin_names
            .chain(unknown_modes)
            .chain(container_directories)
            .chain(task_driven_containers)
            .chain(replace_without_selector)
            .collect()
    }
}

/// The absolute directory that holds the config file at `config_path`.
///
/// Uses [`dunce::canonicalize`], since `std::fs::canonicalize` returns a verbatim `\\?\C:\...`
/// path on Windows. That never compares equal to [`std::env::current_dir`], and it is what users
/// would see in messages.
fn config_directory(config_path: &Path) -> std::io::Result<PathBuf> {
    dunce::canonicalize(
        config_path
            .parent()
            .filter(|parent| parent.as_os_str().is_empty().not())
            .unwrap_or(Path::new(".")),
    )
}

/// Load and parse a `mirrord-up.yaml` configuration file for `mirrord preview up`, `mirrord
/// preview sync`, `mirrord preview down` and `mirrord preview wake`, and resolve the local
/// directories of each service's `sync.files`, the globs of its `sync.prepare.triggered_by` and
/// the `path`s of its `migrations` against the directory of the file.
///
/// Unlike [`load_up_config`], it doesn't check that the local paths exist. The `preview` commands
/// never launch the services' local commands, so a `run.directory` that only exists on a
/// developer's machine must not stop them (e.g. in CI). `mirrord preview up`, `mirrord preview
/// down` and `mirrord preview wake` never read the `sync` directories, so they must work in a
/// checkout without them. `mirrord preview sync` checks the `sync` directories of the services that
/// it previews.
pub fn load_preview_up_config(path: &Path, key: &EnvKey) -> Result<UpConfig, UpError> {
    let mut config = template(&std::fs::read_to_string(path)?, key)?;
    let config_directory = config_directory(path)?;

    for service in config.services.values_mut() {
        service.resolve_migrations_paths(&config_directory);
    }

    for sync in config
        .services
        .values_mut()
        .filter_map(|service| service.sync.as_mut())
    {
        for entry in &mut sync.files {
            entry.local = config_directory.join(&entry.local);
        }

        for glob in sync
            .prepare
            .iter_mut()
            .flat_map(|prepare| &mut prepare.triggered_by)
        {
            *glob = config_directory.join(&*glob);
        }
    }

    Ok(config)
}

/// Load, parse, and resolve local paths (`run.directory`, `migrations` `path`s) in a
/// `mirrord-up.yaml` configuration file.
pub fn load_up_config(path: &Path, key: &EnvKey) -> Result<UpConfig, UpError> {
    let content = std::fs::read_to_string(path)?;
    let mut config = template(&content, key)?;
    config.verify()?;
    let config_directory = config_directory(path)?;

    for (service, service_config) in &mut config.services {
        service_config.resolve_migrations_paths(&config_directory);
        let Some(directory) = &mut service_config.run.directory else {
            continue;
        };

        let was_relative = directory.is_relative();
        if was_relative {
            *directory = config_directory.join(&*directory);
        }
        if directory.is_dir().not() {
            return Err(UpError::InvalidRunDirectory {
                service: service.clone(),
                directory: directory.clone(),
            });
        }
        if was_relative {
            *directory = dunce::canonicalize(&*directory)?;
        }
    }

    Ok(config)
}

/// Workload kinds considered when inferring a target from a service key, in
/// match-priority order: when several kinds have a workload with the same
/// name, the first kind here wins.
const INFERRED_TARGET_TYPES: [TargetType; 4] = [
    TargetType::Deployment,
    TargetType::StatefulSet,
    TargetType::Rollout,
    TargetType::Pod,
];

/// How [`resolve_unresolved_workloads`] reports the targets it infers, and what it does about a
/// service with no workload named after it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Resolution {
    /// `mirrord up` in a terminal: prints each inferred target, and runs a wizard for a service
    /// without one.
    Prompt,
    /// `mirrord up` without a terminal, as IDEs run it: prints each inferred target, and fails on
    /// a service without one, since no one can answer a prompt.
    Fail,
    /// `mirrord preview`: fails like [`Resolution::Fail`], and prints nothing, since the caller
    /// reports the targets the way its output is set up.
    Quiet,
}

/// Resolve every service whose `target.path` is absent by looking the service
/// key up in the cluster (see [`INFERRED_TARGET_TYPES`] for the search order).
/// When no workload matches, [`Resolution::Prompt`] has a wizard let the user
/// pick a different namespace and workload, or exit. Otherwise that fails.
///
/// With [`WorkloadSource::Kubeconfig`], the kube context the user specified via `--context`,
/// `config.services.*.context` or `config.common.context` picks the cluster to look in. With
/// [`WorkloadSource::Operator`], the operator lists the targets and contexts are not used.
async fn resolve_unresolved_workloads(
    up_config: &UpConfig,
    config_path: &Path,
    up_context: UpKubeContext,
    resolution: Resolution,
    source: &WorkloadSource,
    printer: &Printer,
) -> Result<HashMap<UnresolvedTarget, ResolvedTarget>, UpError> {
    let unresolved = up_config.unresolved_targets(up_context.clone());

    let (_, bound_max) = unresolved.size_hint();

    // No unresolved
    if bound_max == Some(0) {
        return Ok(HashMap::new());
    }

    let mut clients = HashMap::new();
    // What `common` and the environment set, which a service's `config_patch` can override.
    let common_accept_invalid_certificates = match source {
        WorkloadSource::Operator(_) => {
            up_config
                .common_layer_config(&mut ConfigContext::default())?
                .accept_invalid_certificates
        }
        WorkloadSource::Kubeconfig => None,
    };

    let mut map = HashMap::new();
    for unresolved_target in unresolved {
        let (lister, kube_context) = match source {
            // Looked up the way the service's session reaches the operator, so a certificate
            // setting in its `config_patch` holds for the lookup that has to succeed first.
            WorkloadSource::Operator(targets) => {
                let accept_invalid_certificates = up_config
                    .services
                    .get(&unresolved_target.workload_name)
                    .map_or(common_accept_invalid_certificates, |service| {
                        service.accept_invalid_certificates(common_accept_invalid_certificates)
                    });
                (
                    Lister::Operator(
                        targets.as_ref(),
                        accept_invalid_certificates.unwrap_or(false),
                    ),
                    None,
                )
            }
            WorkloadSource::Kubeconfig => {
                let kube_context = up_context
                    .clone()
                    .get_context(unresolved_target.kube_context.clone());
                let client = match clients.entry(kube_context.clone()) {
                    Entry::Occupied(client) => client.into_mut(),
                    Entry::Vacant(vacant_entry) => {
                        // create the client we need and add it to the HashMap
                        let kube_config = create_kube_config(
                            up_config.common.accept_invalid_certificates,
                            None::<&str>,
                            kube_context.as_deref().map(Into::into),
                        )
                        .await?;
                        let client =
                            kube::Client::try_from(kube_config).map_err(KubeApiError::from)?;
                        vacant_entry.insert(client)
                    }
                };
                (Lister::Kube(client), kube_context)
            }
        };

        let name = &unresolved_target.workload_name;
        let namespace = unresolved_target
            .namespace
            .as_deref()
            .unwrap_or(lister.default_namespace());

        let listing = lister.workloads(namespace, &INFERRED_TARGET_TYPES).await;
        // In a terminal, a namespace the login may not list goes straight to the wizard, which
        // offers the others; without one, the refusal ends the run with the permission it names.
        let workloads = if resolution == Resolution::Prompt {
            skip_forbidden_namespace(listing, true)?
        } else {
            Some(listing?)
        };
        let found = workloads
            .as_deref()
            .and_then(|workloads| find_by_name(workloads, name));
        let resolved = match found {
            Some(path) => {
                if resolution != Resolution::Quiet {
                    printer.note(Some(name), &format!("using {path}"));
                }
                ResolvedTarget {
                    resolved: SpecifiedTarget {
                        path: Some(Target::from_str(path)?),
                        namespace: unresolved_target.namespace.clone(),
                        ..Default::default()
                    },
                }
            }
            None if resolution != Resolution::Prompt => {
                return Err(UpError::NoInferredTarget {
                    service: name.clone(),
                    namespace: namespace.to_owned(),
                });
            }
            None => {
                // A skipped namespace has said why already.
                if workloads.is_some() {
                    println!(
                        "{name}: No workload named \"{name}\" found in namespace \"{namespace}\"{}.",
                        kube_context
                            .map(|context| format!(" using context \"{context}\""))
                            .unwrap_or_default()
                    );
                }
                prompt_for_target(lister, name, config_path).await?
            }
        };

        map.insert(unresolved_target, resolved);
    }

    Ok(map)
}

/// Lists workload paths (`deployment/foo`, `pod/bar/container/baz`, ...) of
/// the `kinds` living in `namespace`, in the order of `kinds`.
///
/// A kind that the user is not allowed to list counts as having no
/// workloads, so that the user can still pick from the other kinds. Each kind
/// is listed on its own, because `KubeResourceSeeker::filtered` fails as a
/// whole when one kind fails, and it returns the errors of pods. It returns
/// no error for the other kinds.
async fn list_workloads(
    client: &kube::Client,
    namespace: &str,
    kinds: &[TargetType],
) -> Result<Vec<String>, UpError> {
    let seeker = &KubeResourceSeeker {
        client,
        namespace,
        copy_target: false,
    };

    // `operator_active: true` only lifts the seeker's restriction on listing
    // operator-only kinds (statefulsets); the listing itself is plain
    // Kubernetes API access.
    let listings = futures::future::try_join_all(kinds.iter().map(|&kind| async move {
        match seeker.filtered(vec![kind], true).await {
            Err(KubeApiError::KubeError(kube::Error::Api(status)))
                if status.code == StatusCode::FORBIDDEN =>
            {
                Ok(Vec::new())
            }
            listing => listing,
        }
    }))
    .await?;

    Ok(listings.concat())
}

async fn list_namespaces(client: &kube::Client) -> Result<Vec<String>, UpError> {
    let seeker = KubeResourceSeeker {
        client,
        namespace: client.default_namespace(),
        copy_target: false,
    };

    let namespaces = seeker
        .list_all_clusterwide::<Namespace>(None)
        .try_filter_map(|namespace| std::future::ready(Ok(namespace.metadata.name)))
        .try_collect()
        .await;

    match namespaces {
        Ok(namespaces) => Ok(namespaces),
        // Users whose permissions are limited to some namespaces can't list
        // namespaces, but can still pick a workload in their default one.
        Err(kube::Error::Api(status)) if status.code == StatusCode::FORBIDDEN => {
            let namespace = client.default_namespace().to_owned();
            println!(
                "You can't list the namespaces of the cluster, using namespace \"{namespace}\"."
            );
            Ok(vec![namespace])
        }
        Err(error) => Err(KubeApiError::KubeError(error).into()),
    }
}

/// Skips a namespace the operator login may not list targets in when `another_namespace` can be
/// picked: says why and returns `None`, so the wizard moves on, the way a kind the user may not
/// list counts as empty through the kubeconfig ([`list_workloads`]). With no other namespace, the
/// refusal stays the error, since it names the permission to ask for. Other failures stay errors.
fn skip_forbidden_namespace(
    listing: Result<Vec<String>, UpError>,
    another_namespace: bool,
) -> Result<Option<Vec<String>>, UpError> {
    match listing {
        Err(error @ UpError::OperatorTargetsForbidden { .. }) if another_namespace => {
            println!("{error}.");
            Ok(None)
        }
        listing => listing.map(Some),
    }
}

/// First path in `workloads` whose workload name matches `name` (paths look
/// like `kind/name[/container/c]`, so the name is the second segment).
fn find_by_name<'w>(workloads: &'w [String], name: &str) -> Option<&'w str> {
    workloads
        .iter()
        .map(String::as_str)
        .find(|path| path.split('/').nth(1) == Some(name))
}

/// Runs a blocking inquire prompt on the blocking thread pool.
///
/// The CLI drives this crate on a current-thread tokio runtime, so prompting
/// directly from an async fn would freeze the entire runtime (including the
/// kube client's background connection tasks) for as long as the user is
/// deciding.
async fn prompt<T: Send + 'static>(
    prompt: impl FnOnce() -> Result<T, inquire::InquireError> + Send + 'static,
) -> Result<T, UpError> {
    tokio::task::spawn_blocking(prompt)
        .await
        .map_err(UpError::Panic)?
        .map_err(UpError::from)
}

/// Fallback wizard for a service key with no matching workload: pick a
/// namespace and workload from the cluster, or exit.
///
/// Once a workload is chosen the user is offered to persist it back to
/// `config_path` (as `services.<service_name>.target`), so the next run uses it
/// directly without asking again.
async fn prompt_for_target(
    lister: Lister<'_>,
    service_name: &str,
    config_path: &Path,
) -> Result<ResolvedTarget, UpError> {
    const SEARCH: &str = "Search in a different namespace";
    const EXIT: &str = "Exit";

    let choice =
        prompt(|| Select::new("What would you like to do?", vec![SEARCH, EXIT]).prompt()).await?;

    if choice == EXIT {
        return Err(UpError::Exited);
    }

    let namespaces = lister.namespaces().await?;
    let PickedTarget::Workload { target, namespace } =
        pick_workload(lister, &namespaces, &INFERRED_TARGET_TYPES, false).await?
    else {
        unreachable!("targetless is not offered");
    };

    offer_to_save_target(config_path, service_name, &target.to_string(), &namespace).await?;

    Ok(ResolvedTarget {
        resolved: SpecifiedTarget {
            path: Some(target),
            namespace: Some(namespace.into()),
            ..Default::default()
        },
    })
}

/// What the user picked with [`pick_workload`].
enum PickedTarget {
    /// A workload and its namespace.
    Workload { target: Target, namespace: String },

    /// No target. Only offered when [`pick_workload`] is asked to.
    Targetless,
}

/// Lets the user pick one of `namespaces`, starting at the namespace of the
/// kube context, and then a workload of one of the `kinds` in it. When
/// `targetless` is set, the workload prompt also offers to run without a
/// target.
///
/// Both `mirrord up init` and the fallback wizard of `mirrord up` pick
/// workloads with this, so that they look the same.
///
/// When a namespace has nothing that the user can list, the user picks
/// another namespace. When it is the only namespace, there is nothing else to
/// pick, so that is an error. When `targetless` is set, running without a
/// target needs no workload, so the workload prompt still offers it, together
/// with picking another namespace when there is one.
async fn pick_workload(
    lister: Lister<'_>,
    namespaces: &[String],
    kinds: &[TargetType],
    targetless: bool,
) -> Result<PickedTarget, UpError> {
    const TARGETLESS: &str = "Run without a target (outgoing traffic only)";
    const PICK_ANOTHER: &str = "Pick another namespace";

    let starting_cursor = namespaces
        .iter()
        .position(|namespace| namespace == lister.default_namespace())
        .unwrap_or_default();
    let can_pick_another = namespaces.len() > 1;

    loop {
        let namespace = {
            let namespaces = namespaces.to_vec();
            prompt(move || {
                Select::new("Select a namespace:", namespaces)
                    .with_starting_cursor(starting_cursor)
                    .prompt()
            })
            .await?
        };

        let mut options =
            skip_forbidden_namespace(lister.workloads(&namespace, kinds).await, can_pick_another)?
                .unwrap_or_default();
        if options.is_empty() {
            if targetless.not() && can_pick_another.not() {
                return Err(UpError::NoWorkloads(namespace));
            }
            println!("Found no workloads that you can list in namespace \"{namespace}\".");
            if targetless.not() {
                continue;
            }
            if can_pick_another {
                options.push(PICK_ANOTHER.to_owned());
            }
        }
        if targetless {
            options.push(TARGETLESS.to_owned());
        }

        let path = {
            let message = format!("Select a workload in \"{namespace}\":");
            prompt(move || Select::new(&message, options).prompt()).await?
        };

        match path.as_str() {
            TARGETLESS => return Ok(PickedTarget::Targetless),
            PICK_ANOTHER => continue,
            _ => {
                return Ok(PickedTarget::Workload {
                    target: Target::from_str(&path)?,
                    namespace,
                });
            }
        }
    }
}

/// Ask whether to persist the chosen target (`path` + `namespace`) to the
/// service's `target` in the config, and do so if the user agrees.
///
/// Writing back is best-effort: a patch failure is reported but does not abort
/// the run, since the target has already been resolved in memory.
async fn offer_to_save_target(
    config_path: &Path,
    service_name: &str,
    path: &str,
    namespace: &str,
) -> Result<(), UpError> {
    let message = format!(
        "Save target \"{path}\" in namespace \"{namespace}\" to {} for next time?",
        config_path.display()
    );

    // We have to handle the case where the user just abandons the prompt (cancel it with
    // Esc/Ctrl-C).
    let save = match prompt(move || Confirm::new(&message).with_default(true).prompt()).await {
        Ok(save) => save,
        Err(error) if error.is_user_cancelled() => false,
        Err(error) => return Err(error),
    };
    if save.not() {
        return Ok(());
    }

    match save_target(config_path, service_name, path, namespace) {
        Ok(()) => println!("Saved target to {}.", config_path.display()),
        Err(error) => eprintln!("Failed to save target to config: {error}"),
    }

    Ok(())
}

/// Sets `services.<service_name>.target` to the chosen `path` and `namespace`
/// in the config file, creating the `target` mapping if it is absent.
///
/// Uses `yamlpatch` so the rest of the document -- comments, key order,
/// formatting -- is preserved instead of being rewritten by a full re-serialize.
fn save_target(
    config_path: &Path,
    service_name: &str,
    path: &str,
    namespace: &str,
) -> Result<(), UpError> {
    let document = Document::new(std::fs::read_to_string(config_path)?)?;

    let patch = Patch {
        route: route!("services", service_name),
        operation: Op::MergeInto {
            key: "target".to_owned(),
            updates: [
                ("path".to_owned(), path.to_owned().into()),
                ("namespace".to_owned(), namespace.to_owned().into()),
            ]
            .into_iter()
            .collect(),
        },
    };

    let patched = apply_yaml_patches(&document, &[patch])?;
    std::fs::write(config_path, patched.source())?;
    Ok(())
}

/// Generate the [`mirrord_config::LayerConfig`] of every service based on the provided
/// [`UpConfig`] and [`EnvKey`], resolving the targets left to the cluster. The configs are
/// handed to [`launch`], after the caller checked what needs the operator.
///
/// A service with no `target.path` and no workload named after it gets a wizard to pick its
/// target when `interactive` is set, and fails with [`UpError::NoInferredTarget`] otherwise.
/// Set `interactive` only if the terminal can answer and [`Printer::can_prompt`] permits it.
///
/// `source` says where workloads are looked up. `printer` reports inferred targets and
/// working-directory warnings in the run's output format.
pub async fn resolve_services(
    up_config: UpConfig,
    config_path: &Path,
    kube_context_arg: Option<Arc<str>>,
    key: &EnvKey,
    interactive: bool,
    source: &WorkloadSource,
    printer: &Printer,
) -> Result<Vec<SubprocessCfg>, UpError> {
    let invocation_directory = std::env::current_dir()?;
    let config_directory = config_directory(config_path)?;
    if invocation_directory != config_directory {
        let config_name = config_path.file_name().unwrap_or(config_path.as_os_str());
        for (service, config) in &up_config.services {
            if config.run.directory.is_none() {
                printer.note(
                    Some(service),
                    &format!(
                        "no `run.directory` set, running from {} ({} is in {})",
                        invocation_directory.display(),
                        Path::new(config_name).display(),
                        config_directory.display(),
                    ),
                );
            }
        }
    }

    let up_context = UpKubeContext {
        command_arg: kube_context_arg,
        common_context: up_config.common.context.clone(),
    };

    let resolution = if interactive {
        Resolution::Prompt
    } else {
        Resolution::Fail
    };
    let mut resolved_targets = resolve_unresolved_workloads(
        &up_config,
        config_path,
        up_context.clone(),
        resolution,
        source,
        printer,
    )
    .await?;

    let service_configs = up_config.service_configs(
        key,
        &mut resolved_targets,
        up_context,
        &mut ConfigContext::default(),
    )?;

    validate_targets(&service_configs).map_err(UpError::Mode)?;

    verify_task_driven(&service_configs)?;

    Ok(service_configs)
}

/// Checks the final config of each task-driven service, which `config_patch` may have changed.
/// A task-driven service's sessions run without the filters, so their own verification doesn't
/// see them.
fn verify_task_driven(service_configs: &[SubprocessCfg]) -> Result<(), UpError> {
    for service in service_configs.iter().filter(|service| service.task_driven) {
        let target = &service.config.target;
        let watchable = matches!(
            &target.path,
            Some(Target::Serverless(ServerlessTarget {
                container: None,
                ..
            }))
        ) && (target.tag_filter.is_some() || target.jq_filter.is_some());
        if watchable.not() {
            return Err(UpError::TaskDrivenTarget {
                service: service.service_name.clone(),
            });
        }
        service
            .config
            .verify_task_selector()
            .map_err(|source| UpError::TaskSelector {
                service: service.service_name.clone(),
                source: Box::new(source),
            })?;
    }

    Ok(())
}

/// Generate the [`mirrord_config::LayerConfig`] of every service's `mirrord preview up` or
/// `mirrord preview sync` session, resolving the targets left to the cluster like
/// [`resolve_services`] does, but without ever prompting. The caller drops the services that get
/// no preview with [`UpConfig::select_preview_images`] before calling this, and sets each
/// config's `feature.preview.image` to the one it picked. A service without a target is
/// assembled like any other; whether its preview can run is for the CLI's `prepare` to decide.
/// Targets are looked up through `source`, the operator's target list under an operator login.
pub async fn resolve_preview_services(
    up_config: UpConfig,
    config_path: &Path,
    kube_context_arg: Option<Arc<str>>,
    key: &EnvKey,
    source: &WorkloadSource,
) -> Result<Vec<SubprocessCfg>, UpError> {
    let up_context = UpKubeContext {
        command_arg: kube_context_arg,
        common_context: up_config.common.context.clone(),
    };

    if let Some((service, _)) = up_config
        .services
        .iter()
        .filter(|(_, service)| service.is_task_driven())
        .min_by_key(|(service, _)| *service)
    {
        return Err(UpError::TaskDrivenPreview {
            service: service.clone(),
        });
    }

    let printer = Printer::new(OutputFormat::Text);
    let mut resolved_targets = resolve_unresolved_workloads(
        &up_config,
        config_path,
        up_context.clone(),
        Resolution::Quiet,
        source,
        &printer,
    )
    .await?;

    up_config.assemble_services(
        key,
        &mut resolved_targets,
        up_context,
        &mut ConfigContext::default(),
        SessionKind::Preview,
    )
}

/// Spawn a child mirrord process for each of `service_configs`. Stdout/stderr from
/// children will be printed to the console, prefixed with the name of
/// the session.
///
/// A task-driven service ([`SubprocessCfg::task_driven`]) gets no child at startup. It gets one
/// for every task its watch in `watches` reports, which the caller opened for every such
/// service, under the service's name.
///
/// `ready` is filled with the time-to-ready once every session has signalled
/// readiness, and with the branch databases the sessions report (see [`ReadyTracker`]).
///
/// `debug` names the services whose programs are held for a debugger (see [`MIRRORD_DEBUG_HOLD`]).
/// [`UpConfig::select_services`] has checked that each is one of the services launched.
///
/// Each session reports its progress in `simple` mode, or in `json` when `mirrord up`'s own
/// [`MIRRORD_PROGRESS_ENV`] asks for it, or `printer` writes JSON. An IDE then reads each
/// session's steps as it reads a `mirrord exec` of its own, behind the service's prefix, or as
/// the service's `progress` events.
///
/// `kube_credentials` is the run's shared kube credential file, which the sessions of services
/// with `experimental.share_kube_credentials` read instead of running the kubeconfig's credential
/// helper themselves.
///
/// Returns when the user stops the session, when one of the child sessions of a service that isn't
/// task-driven exits, or when the watch of a task-driven service fails.
pub async fn launch(
    service_configs: Vec<SubprocessCfg>,
    correlation_id: Uuid,
    debug: &[String],
    ready: ReadyTracker,
    mut watches: HashMap<Arc<str>, TaskWatch>,
    printer: Printer,
    kube_credentials: Option<&Path>,
) -> Result<(), UpError> {
    let output = printer.format();
    let line_mode = match output {
        OutputFormat::Json => LineMode::Json,
        OutputFormat::Text => LineMode::from_env().unwrap_or(LineMode::Simple),
    };
    let (task_driven, plain): (Vec<_>, Vec<_>) = service_configs
        .into_iter()
        .partition(|config| config.task_driven);
    let commands = service_commands(
        plain,
        correlation_id,
        debug,
        line_mode,
        output,
        kube_credentials,
    )?;
    let task_commands = task_driven
        .into_iter()
        .map(|config| {
            // Documented as the caller's duty above.
            let watch = watches
                .remove(&config.service_name)
                .expect("the caller of `launch` opens a watch for every task-driven service");
            task_commands(
                config,
                correlation_id,
                watch,
                line_mode,
                output,
                kube_credentials,
            )
        })
        .collect::<Result<_, _>>()?;
    process::run(commands, task_commands, ready, printer).await
}

/// The `mirrord exec`/`mirrord container` command, and `run.pre_command`, of every service.
///
/// Only the services named in `debug` get [`MIRRORD_DEBUG_HOLD`], and the address of a .NET
/// diagnostic port made for each of them, [`MIRRORD_DEBUG_DOTNET_PORT`]. Nothing else `up` starts
/// gets either, nor inherits them from `mirrord up`'s own environment, so it runs as usual whatever
/// that holds: a pre-command builds without anything pausing.
///
/// Must be called within a tokio runtime, which the ports register with.
fn service_commands(
    service_configs: Vec<SubprocessCfg>,
    correlation_id: Uuid,
    debug: &[String],
    line_mode: LineMode,
    output: OutputFormat,
    kube_credentials: Option<&Path>,
) -> Result<Vec<process::ServiceCommands>, UpError> {
    service_configs
        .into_iter()
        .map(|config| {
            let SubprocessCfg {
                config,
                service_name,
                run,
                sync: _,
                mode: _,
                incoming: _,
                db_branches_origin: _,
                queues_origin: _,
                task_driven: _,
                replace_task: _,
                autoscale_origin: _,
            } = config;

            let debugged = debug.iter().any(|name| **name == *service_name);
            let dotnet_port = if debugged {
                Some(
                    DiagnosticPort::create().map_err(|source| UpError::DiagnosticPort {
                        name: service_name.clone(),
                        source,
                    })?,
                )
            } else {
                None
            };
            let session = session_command(
                &config,
                &service_name,
                &run,
                correlation_id,
                dotnet_port.as_ref(),
                line_mode,
                output,
                kube_credentials,
            )?;

            Ok(process::ServiceCommands {
                pre: pre_command(&run),
                name: service_name,
                debugged,
                dotnet_port,
                session,
            })
        })
        .collect()
}

/// Drops the entries of an outer `mirrord up` from the diagnostic ports `command` inherits.
///
/// A program `up` starts without `mirrord exec`, a pre-command, inherits `up`'s own environment.
/// When `up` runs in another `mirrord up`'s debugged tree, that holds the outer port, which may be
/// gone by the time a .NET program of the pre-command starts, and would then pause it forever.
/// `exec` does the same for the programs it starts.
fn without_stale_dotnet_ports(command: &mut tokio::process::Command) {
    for name in [
        dotnet_ports::DOTNET_DIAGNOSTIC_PORTS,
        dotnet_ports::COMPLUS_DIAGNOSTIC_PORTS,
    ] {
        let Ok(value) = std::env::var(name) else {
            continue;
        };
        match dotnet_ports::without_mirrord_entries(&value) {
            Some(kept) => command.env(name, kept),
            None => command.env_remove(name),
        };
    }
}

/// What runs a task-driven service: its `run.pre_command`, the watch for its tasks, and the
/// session of each task.
///
/// A task's session runs the service's config with the filters removed and the target pinned to
/// the task's replica, and it appends the task's arguments to `run.command`.
fn task_commands(
    config: SubprocessCfg,
    correlation_id: Uuid,
    watch: TaskWatch,
    line_mode: LineMode,
    output: OutputFormat,
    kube_credentials: Option<&Path>,
) -> Result<process::TaskServiceCommands, UpError> {
    let SubprocessCfg {
        mut config,
        service_name,
        run,
        ..
    } = config;
    let Some(Target::Serverless(target)) = config.target.path.clone() else {
        unreachable!("`resolve_services` accepts the filters only on a serverless target");
    };
    config.target.tag_filter = None;
    config.target.jq_filter = None;

    let TaskWatch { tasks, owners, .. } = watch;
    let pre = pre_command(&run);
    let name = service_name.clone();
    let kube_credentials = kube_credentials.map(Path::to_owned);
    let instance = move |replica: &ReplicaId| {
        let mut config = config.clone();
        config.target.path = Some(Target::Serverless(ServerlessTarget {
            serverless: target.serverless.clone(),
            container: Some(replica.to_string()),
        }));
        let mut session = session_command(
            &config,
            &service_name,
            &run,
            correlation_id,
            None,
            line_mode,
            output,
            kube_credentials.as_deref(),
        )?;
        session.env(APPEND_REMOTE_ARGV_ENV, "1");
        Ok(session)
    };

    Ok(process::TaskServiceCommands {
        name,
        pre,
        instance: Box::new(instance),
        replace: owners,
        tasks,
    })
}

/// The `mirrord exec`/`mirrord container` child that runs `run.command` under `config`.
///
/// The session reports progress in `line_mode`; [`SESSION_OUTPUT_ENV`] asks it to report its
/// final error in the run's output format.
///
/// A `mirrord exec` session of a service with `experimental.share_kube_credentials` gets the
/// run's `kube_credentials` file.
#[allow(clippy::too_many_arguments)]
fn session_command(
    config: &LayerConfig,
    service_name: &str,
    run: &RunConfig,
    correlation_id: Uuid,
    dotnet_port: Option<&DiagnosticPort>,
    line_mode: LineMode,
    output: OutputFormat,
    kube_credentials: Option<&Path>,
) -> Result<Command, UpError> {
    let encoded_cfg = config.encode()?;

    let mut cmd = resolve_tokio_command(std::env::current_exe()?);
    if let Some(port) = dotnet_port {
        cmd.env(MIRRORD_DEBUG_HOLD, env::REQUESTED)
            .env(MIRRORD_DEBUG_DOTNET_PORT, port.address());
    } else {
        cmd.env_remove(MIRRORD_DEBUG_HOLD)
            .env_remove(MIRRORD_DEBUG_DOTNET_PORT);
    }
    match output {
        OutputFormat::Json => cmd.env(SESSION_OUTPUT_ENV, SESSION_OUTPUT_JSON),
        OutputFormat::Text => cmd.env_remove(SESSION_OUTPUT_ENV),
    };
    cmd.env(RESOLVED_CONFIG_ENV, encoded_cfg)
        .env(MIRRORD_PROGRESS_ENV, line_mode.as_str())
        .env(MIRRORD_UP_CORRELATION_ID_ENV, correlation_id.to_string())
        .env(SERVICE_NAME_ENV, service_name)
        .arg(<&'static str>::from(&run.r#type));
    // An argument, never an environment variable: this command's environment reaches the
    // service's program.
    if let Some(file) = kube_credentials
        && config.experimental.share_kube_credentials
        && run.r#type == RunType::Exec
    {
        cmd.arg(format!("--{FILE_OPTION}")).arg(file);
    }
    cmd.arg("--")
        .args(&run.command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(directory) = &run.directory {
        cmd.current_dir(directory);
    }
    Ok(cmd)
}

/// The service's `run.pre_command`, run to completion without mirrord, if it has one.
fn pre_command(run: &RunConfig) -> Option<Command> {
    run.pre_command.split_first().map(|(program, args)| {
        let mut pre = resolve_tokio_command(program);
        pre.args(args)
            .env_remove(MIRRORD_DEBUG_HOLD)
            .env_remove(MIRRORD_DEBUG_DOTNET_PORT)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(directory) = &run.directory {
            pre.current_dir(directory);
        }
        without_stale_dotnet_ports(&mut pre);
        pre
    })
}

#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests {
    use super::*;

    /// The final config of a task-driven service, `config_patch` applied, must still name a
    /// serverless service without a replica, with a filter.
    #[rstest::rstest]
    #[case::watchable("path: serverless/reports", "{}", true)]
    #[case::replica("path: serverless/reports/container/replica-a", "{}", false)]
    #[case::patch_removes_the_filter(
        "path: serverless/reports",
        "{target: {tag_filter: null}}",
        false
    )]
    #[case::patch_changes_the_path(
        "path: serverless/reports",
        "{target: {path: deployment/reports, tag_filter: null}}",
        false
    )]
    fn task_driven_services_need_a_watchable_final_target(
        #[case] path: &str,
        #[case] patch: &str,
        #[case] valid: bool,
    ) {
        let key = EnvKey::Provided("key".to_owned());
        let services = template(
            &format!(
                "common:\n  operator: true\nservices:\n  reports:\n    target:\n      {path}\n      \
                 tag_filter: {{company_id: '^1234$'}}\n    config_patch: {patch}\n    run:\n      \
                 command: [x]\n"
            ),
            &key,
        )
        .unwrap()
        .service_configs(
            &key,
            &mut HashMap::new(),
            UpKubeContext::default(),
            &mut ConfigContext::default(),
        )
        .unwrap();

        match verify_task_driven(&services) {
            Ok(()) => assert!(valid, "the target was accepted"),
            Err(UpError::TaskDrivenTarget { service }) => {
                assert!(valid.not(), "the target was refused");
                assert_eq!(&*service, "reports");
            }
            Err(error) => panic!("unexpected error: {error}"),
        }
    }

    /// The filters need `operator: true`, which the global config or an operator login can give
    /// when the up file doesn't set it. What the up file sets, in `common` or in a service's
    /// `config_patch`, wins.
    #[rstest::rstest]
    #[case::default("", "", Some(true), true)]
    #[case::default_with_a_patch("", "config_patch: {}", Some(true), true)]
    #[case::no_setting("", "", None, false)]
    #[case::common_wins("operator: false", "", Some(true), false)]
    #[case::patch_wins("", "config_patch: {operator: false}", Some(true), false)]
    fn task_driven_services_see_the_default_operator(
        #[case] common: &str,
        #[case] patch: &str,
        #[case] default: Option<bool>,
        #[case] valid: bool,
    ) {
        let key = EnvKey::Provided("key".to_owned());
        let mut up_config = template(
            &format!(
                "common:\n  {common}\nservices:\n  reports:\n    target:\n      path: \
                 serverless/reports\n      tag_filter: {{company_id: '^1234$'}}\n    {patch}\n    \
                 run:\n      command: [x]\n"
            ),
            &key,
        )
        .unwrap();
        up_config.default_operator(default);

        let result = up_config
            .service_configs(
                &key,
                &mut HashMap::new(),
                UpKubeContext::default(),
                &mut ConfigContext::default(),
            )
            .and_then(|services| verify_task_driven(&services));

        assert_eq!(result.is_ok(), valid, "{result:?}");
    }

    #[test]
    fn deliberate_wizard_cancellation_is_not_a_failure() {
        for error in [
            UpError::Exited,
            UpError::Inquire(inquire::InquireError::OperationCanceled),
            UpError::Inquire(inquire::InquireError::OperationInterrupted),
        ] {
            assert!(error.is_user_cancelled());
        }
        assert!(
            UpError::Inquire(inquire::InquireError::NotTTY)
                .is_user_cancelled()
                .not()
        );
    }

    /// A typo in a field or a value gets the closest allowed name added to the message. The rest
    /// of the message (allowed names, line, column and snippet) is the same as without it.
    #[rstest::rstest]
    #[case::field_typo(
        "services:\n  api:\n    tagret: none\n    run:\n      command: [x]\n",
        Some("target")
    )]
    #[case::value_typo(
        "modes:\n  m:\n    incoming: splt\nservices:\n  api:\n    run:\n      command: [x]\n",
        Some("split")
    )]
    #[case::value_in_uppercase(
        "modes:\n  m:\n    incoming: MIRROR\nservices:\n  api:\n    run:\n      command: [x]\n",
        Some("mirror")
    )]
    #[case::unrelated_value(
        "modes:\n  m:\n    incoming: zzzzzz\nservices:\n  api:\n    run:\n      command: [x]\n",
        None
    )]
    #[case::other_error("services:\n  api:\n    default_mode: split\n", None)]
    fn parse_error_suggests_closest_name(#[case] yaml: &str, #[case] suggestion: Option<&str>) {
        let UpError::Parse(parse_error) =
            template(yaml, &EnvKey::Provided("key".to_owned())).unwrap_err()
        else {
            panic!("expected a parse error");
        };
        let default_message = format!("failed to parse mirrord-up config: {parse_error}");
        let message = UpError::Parse(parse_error).to_string();

        match suggestion {
            Some(suggestion) => {
                let hint = format!("; did you mean `{suggestion}`?");
                assert!(message.contains(&hint), "no `{hint}` in: {message}");
                assert_eq!(message.replace(&hint, ""), default_message);
            }
            None => assert_eq!(message, default_message),
        }
    }

    /// The report shows the YAML snippet once: in the message, with its suggestion.
    #[test]
    fn parse_error_report_shows_the_snippet_once() {
        let yaml =
            "modes:\n  m:\n    incoming: mirorr\nservices:\n  api:\n    run:\n      command: [x]\n";
        let error = template(yaml, &EnvKey::Provided("key".to_owned())).unwrap_err();

        let mut report = String::new();
        miette::GraphicalReportHandler::new_themed(miette::GraphicalTheme::unicode_nocolor())
            .render_report(&mut report, &error)
            .expect("rendering into a String can't fail");

        assert_eq!(
            report.matches("--> <input>").count(),
            1,
            "the parse error must not repeat as its own source:\n{report}"
        );
    }

    /// An entry named after a built-in mode may set only `db_branching`.
    #[rstest::rstest]
    fn verify_rejects_builtin_entry_setting_more_than_db_branching(
        #[values("split", "replace", "mirror")] name: &str,
    ) {
        let yaml = format!(
            "modes:\n  {name}:\n    incoming: mirror\nservices:\n  api:\n    run:\n      command: [x]\n"
        );
        let config = template(&yaml, &EnvKey::Provided("key".to_owned())).unwrap();

        let Err(UpError::BuiltinModeName(BuiltinModeName(builtin))) = config.verify() else {
            panic!("expected a built-in name error");
        };
        assert_eq!(&*builtin, name);
    }

    /// An unknown `default_mode` fails `verify`, naming the closest and every known mode.
    #[test]
    fn verify_rejects_unknown_default_mode() {
        let yaml = "modes:\n  fast: {}\nservices:\n  api:\n    default_mode: fsat\n    run:\n      command: [x]\n";
        let config = template(yaml, &EnvKey::Provided("key".to_owned())).unwrap();

        let Err(UpError::UnknownMode(UnknownMode {
            name,
            suggestion,
            known,
        })) = config.verify()
        else {
            panic!("expected an unknown mode error");
        };
        assert_eq!(&*name, "fsat");
        assert_eq!(suggestion.as_deref(), Some("fast"));
        assert_eq!(
            known.iter().map(AsRef::as_ref).collect::<Vec<&str>>(),
            ["split", "replace", "mirror", "fast"]
        );
    }

    #[test]
    fn template_key_in_env_override() {
        let yaml = r#"
services:
  my-service:
    target:
      path: deployment/my-app
    env:
      override:
        SESSION_ID: "{{ key }}"
    run:
      command: ["node", "app.js"]
"#;

        let config = template(yaml, &EnvKey::Provided("test-session".to_owned())).unwrap();
        assert_eq!(
            config.services["my-service"]
                .env
                .r#override
                .as_ref()
                .unwrap()["SESSION_ID"],
            "test-session"
        );
    }

    #[test]
    fn template_key_in_command_and_env() {
        let yaml = r#"
services:
  logger:
    env:
      override:
        SESSION_KEY: "{{ key }}"
    run:
      command: ["python", "logger.py", "--session", "{{ key }}"]
"#;

        let config = template(yaml, &EnvKey::Provided("debug-run".to_owned())).unwrap();
        assert_eq!(
            config.services["logger"].run.command,
            vec!["python", "logger.py", "--session", "debug-run"]
        );
        assert_eq!(
            config.services["logger"].env.r#override.as_ref().unwrap()["SESSION_KEY"],
            "debug-run"
        );
    }

    /// A relative `run.directory` resolves to a plain absolute path, without the `\\?\` prefix
    /// that Windows canonicalization adds.
    #[test]
    fn relative_run_directory_resolves_to_a_plain_path() {
        let directory = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(directory.path().join("web")).unwrap();
        let config_path = directory.path().join("mirrord-up.yaml");
        std::fs::write(
            &config_path,
            "services:\n  api:\n    target: none\n    run:\n      directory: web\n      command: [x]\n",
        )
        .unwrap();

        let config = load_up_config(&config_path, &EnvKey::Provided("key".to_owned())).unwrap();
        let run_directory = config.services["api"].run.directory.as_ref().unwrap();
        assert!(run_directory.is_absolute());
        assert!(run_directory.ends_with("web"));
        assert!(
            run_directory.to_str().unwrap().starts_with(r"\\?\").not(),
            "{} is a verbatim path",
            run_directory.display()
        );
    }

    /// `--debug` holds exactly the programs it names: each named service's `mirrord exec` gets
    /// the hold, and the one in between, not named, has it removed, so it runs as usual even if
    /// `mirrord up`'s own environment holds.
    #[tokio::test]
    async fn only_the_debugged_services_are_held() {
        let commands = debugged_services_commands();

        let holds: HashMap<_, _> = commands
            .iter()
            .map(|commands| {
                (
                    commands.name.to_string(),
                    env_of(&commands.session, MIRRORD_DEBUG_HOLD),
                )
            })
            .collect();
        assert_eq!(
            holds,
            HashMap::from([
                ("api".to_owned(), Some(Some(env::REQUESTED.to_owned()))),
                ("web".to_owned(), Some(None)),
                ("worker".to_owned(), Some(Some(env::REQUESTED.to_owned()))),
            ]),
            "only the services `--debug` names may wait for an IDE to release them"
        );
    }

    /// Each debugged service's `mirrord exec` gets the address of a port of its own, which its
    /// .NET runtimes pause on; the one in between, not named, has it removed.
    #[tokio::test]
    async fn only_the_debugged_services_get_a_diagnostic_port() {
        let commands = debugged_services_commands();

        for commands in &commands {
            let address = env_of(&commands.session, MIRRORD_DEBUG_DOTNET_PORT);
            match &commands.dotnet_port {
                Some(port) => assert_eq!(
                    address,
                    Some(Some(port.address().to_owned())),
                    "{} is debugged, so its runtimes pause on its own port",
                    commands.name
                ),
                None => assert_eq!(
                    address,
                    Some(None),
                    "{} isn't debugged, so it gets no port, whatever `up` inherited",
                    commands.name
                ),
            }
        }
        let debugged = commands
            .iter()
            .filter(|commands| commands.dotnet_port.is_some())
            .map(|commands| commands.name.to_string())
            .collect::<Vec<_>>();
        assert_eq!(debugged, ["api", "worker"]);
    }

    /// A pre-command runs without `mirrord exec`, so nothing may hold it or pause its .NET
    /// programs, a build's compiler server included, even when its service is debugged.
    #[tokio::test]
    async fn no_pre_command_is_held_or_paused() {
        let commands = debugged_services_commands();

        for commands in &commands {
            let Some(pre) = &commands.pre else {
                continue;
            };
            for name in [MIRRORD_DEBUG_HOLD, MIRRORD_DEBUG_DOTNET_PORT] {
                assert_eq!(
                    env_of(pre, name),
                    Some(None),
                    "{}'s pre-command must have {name} removed",
                    commands.name
                );
            }
        }
    }

    /// `exec` drops a port it inherits from an outer `mirrord up` as stale, by its address, so
    /// the address `up` makes must be one it recognizes.
    #[tokio::test]
    async fn a_services_port_is_one_exec_recognizes_as_mirrords() {
        let commands = debugged_services_commands();

        for port in commands
            .iter()
            .filter_map(|commands| commands.dotnet_port.as_ref())
        {
            assert!(
                dotnet_ports::is_mirrord_entry(&dotnet_ports::entry(port.address())),
                "{} must read as mirrord's own",
                port.address()
            );
        }
    }

    /// The commands of `testdata/debugged-services.yaml`, with `worker` and `api` debugged.
    fn debugged_services_commands() -> Vec<process::ServiceCommands> {
        let key = EnvKey::Provided("key".to_owned());
        let config = template(include_str!("testdata/debugged-services.yaml"), &key)
            .expect("parse the config");
        let service_configs = config
            .service_configs(
                &key,
                &mut HashMap::new(),
                UpKubeContext::default(),
                &mut ConfigContext::default().strict_env(true),
            )
            .expect("assemble the services");

        let debug = ["worker".to_owned(), "api".to_owned()];
        let mut commands = service_commands(
            service_configs,
            Uuid::nil(),
            &debug,
            LineMode::Simple,
            OutputFormat::Text,
            None,
        )
        .expect("build the commands");
        commands.sort_by(|a, b| a.name.cmp(&b.name));
        commands
    }

    /// Who gets the run's kube credential file among the services of
    /// `testdata/shared-kube-credentials.yaml`.
    #[derive(Debug, PartialEq)]
    enum Credentials {
        /// Its `mirrord exec` gets the file on its command line.
        Shared,
        /// Its session runs the credential helper itself.
        Own,
    }

    /// The credential file's path reaches a service's `mirrord exec` on its command line, and
    /// never in its environment, which its program inherits. Only a `mirrord exec` with the flag
    /// gets it.
    #[rstest::rstest]
    #[case::flag_on("api", Credentials::Shared)]
    #[case::flag_off("web", Credentials::Own)]
    // `mirrord container` runs its internal proxy in a container, where the shim isn't.
    #[case::container("db", Credentials::Own)]
    #[tokio::test]
    async fn the_credential_file_goes_on_the_command_line_never_in_the_environment(
        #[case] service: &str,
        #[case] expected: Credentials,
    ) {
        let file = Path::new("kube-credentials-test-run").join("credentials.json");
        let key = EnvKey::Provided("key".to_owned());
        let config = template(include_str!("testdata/shared-kube-credentials.yaml"), &key)
            .expect("parse the config");
        let service_configs = config
            .service_configs(
                &key,
                &mut HashMap::new(),
                UpKubeContext::default(),
                &mut ConfigContext::default().strict_env(true),
            )
            .expect("assemble the services");
        let commands = service_commands(
            service_configs,
            Uuid::nil(),
            &[],
            LineMode::Simple,
            OutputFormat::Text,
            Some(&file),
        )
        .expect("build the commands");
        let session = &commands
            .iter()
            .find(|commands| *commands.name == *service)
            .expect("the service has commands")
            .session;

        let args = session.as_std().get_args().collect::<Vec<_>>();
        let shared = args
            .windows(2)
            .any(|pair| pair[0] == "--kube-credentials" && pair[1] == file.as_os_str());
        let got = if shared {
            Credentials::Shared
        } else {
            Credentials::Own
        };
        assert_eq!(got, expected, "{service}'s arguments: {args:?}");

        let in_environment = session
            .as_std()
            .get_envs()
            .filter_map(|(name, value)| Some((name, value?)))
            .find(|(_, value)| {
                value
                    .to_string_lossy()
                    .contains("kube-credentials-test-run")
            });
        assert_eq!(
            in_environment, None,
            "the service's program inherits this environment, so the file must never be in it"
        );
    }

    /// What `command` does with `name`: `None` when it leaves it as inherited, `Some(None)` when
    /// it removes it, and `Some(Some(value))` when it sets it.
    fn env_of(command: &tokio::process::Command, name: &str) -> Option<Option<String>> {
        command
            .as_std()
            .get_envs()
            .find(|(set, _)| *set == name)
            .map(|(_, value)| value.map(|value| value.to_string_lossy().into_owned()))
    }

    /// `mirrord preview down` loads the same config as `mirrord preview up`, and must still
    /// delete the previews in a checkout that lacks a `sync` directory.
    #[test]
    fn preview_config_resolves_sync_paths_without_reading_them() {
        let directory = tempfile::TempDir::new().unwrap();
        let config_path = directory.path().join("mirrord-up.yaml");
        std::fs::write(
            &config_path,
            "services:\n  web:\n    run:\n      command: [x]\n    sync:\n      files:\n        - local: missing\n          remote: /app\n      prepare:\n        command: [npm, ci]\n        triggered_by: [missing/package-lock.json]\n      run:\n        command: [npm, start]\n",
        )
        .unwrap();

        let config =
            load_preview_up_config(&config_path, &EnvKey::Provided("key".to_owned())).unwrap();

        // `mirrord preview sync` translates each glob into the container by its place under a
        // `local`, so both must be resolved against the same directory.
        let config_directory = config_directory(&config_path).unwrap();
        let sync = config.services["web"].sync.as_ref().unwrap();
        assert_eq!(sync.files[0].local, config_directory.join("missing"));
        assert_eq!(
            sync.prepare.as_ref().unwrap().triggered_by,
            [config_directory.join("missing/package-lock.json")]
        );
    }

    #[test]
    fn config_patches_are_rendered_with_up_config() {
        let yaml = r#"
services:
  worker:
    target: none
    config_patch:
      feature:
        split_queues:
          "*":
            queue_type: SQS
            jq_filter: '.Body | .session == "{{ key }}"'
    run:
      command: ["echo", "{{ key }}"]
  api:
    target: none
    config_patch:
      feature:
        env:
          override:
            SESSION_ID: "{{ key }}"
    run:
      command: ["echo"]
"#;

        let config = template(yaml, &EnvKey::Provided("jagiellon".to_owned())).unwrap();
        assert_eq!(config.services["worker"].run.command, ["echo", "jagiellon"]);
        assert_eq!(
            config.services["worker"].config_patch.as_ref().unwrap()["feature"]["split_queues"]["*"]
                ["jq_filter"],
            r#".Body | .session == "jagiellon""#
        );
        assert_eq!(
            config.services["api"].config_patch.as_ref().unwrap()["feature"]["env"]["override"]["SESSION_ID"],
            "jagiellon"
        );
    }
}
