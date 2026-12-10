use std::{io, path::PathBuf};

use miette::Diagnostic;
use mirrord_operator::{
    client::preview_sync::PreviewSyncError as PreviewSyncConnectionError,
    crd::preview::{PreviewPodLogs, PreviewSyncConfigError},
    sync::{RejectReason, UnpairReason},
};
use mirrord_up::{PreviewImageError, UpError};
use thiserror::Error;

use super::resources::ResourcesError;
use crate::error::{CliError, GENERAL_BUG, GENERAL_HELP};

const SYNC_FAILED: &str = "Failed to sync the local code into the preview environment";

const SYNC_HELP: &str = "The operator relays the sync to a sidecar in the preview pod. Check that \
    the operator is running and healthy, and see its logs and the logs of the pod's `mirrord-sync` \
    container for details.";

#[derive(Debug, Error, Diagnostic)]
pub(crate) enum PreviewError {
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
    NeedsKubeconfig {
        /// What the run asked for, as the user wrote it.
        feature: &'static str,
        /// The URL of the operator login in use.
        url: String,
    },

    #[error("No image specified for preview environment")]
    #[diagnostic(help(
        "Specify the image using `-i <image>` or set `feature.preview.image` in your mirrord config file."
    ))]
    ImageRequired,

    #[error("No target specified for preview environment")]
    #[diagnostic(help(
        "Specify the target using `-t <target>` or set `target.path` in your mirrord config file."
    ))]
    TargetRequired,

    #[error("No target specified for preview environment")]
    #[diagnostic(help(
        "Specify the target using `-t <target>` or set `target.path` in your mirrord config \
         file. A preview may run without a target only to have the operator provision branch \
         databases: set `feature.db_branches` to do that. A local Redis branch runs on your \
         machine, so it does not count."
    ))]
    TargetOrDbBranchesRequired,

    #[error("Failed to resolve target for preview environment: {0}")]
    #[diagnostic(help("Please check that the target exists and has running pods.{GENERAL_HELP}"))]
    TargetResolutionFailed(String),

    #[error("Failed to create preview session resource: {0}")]
    #[diagnostic(help(
        "Please check that the operator is running and that you have sufficient permissions \
        to create PreviewSession resources in the target namespace.{GENERAL_HELP}"
    ))]
    SessionRejected(String),

    #[error("Failed to create the secret holding preview secret mounts: {0}")]
    #[diagnostic(help(
        "The operator stores your `secret_mounts` file contents in a Kubernetes Secret. \
        Check that the operator is running and healthy, and see its logs for details.{GENERAL_HELP}"
    ))]
    SecretMountFailed(String),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Sync(#[from] PreviewSyncError),

    #[error(
        "Failed to read the TLS client certificate file `{path}` for preview delivery: {error}"
    )]
    #[diagnostic(help(
        "`feature.network.incoming.tls_delivery.client_cert` and `client_key` must be readable PEM \
        files on this machine: the CLI stores their contents in the preview session's Secret so \
        the operator can present them to the preview pod.{GENERAL_HELP}"
    ))]
    TlsClientAuthFile {
        path: PathBuf,
        #[source]
        error: io::Error,
    },

    #[error("Preview session failed: {message}{}", format_preview_logs(logs))]
    #[diagnostic(help(
        "The operator reported a failure while setting up the preview environment. \
        Check the operator logs for more details.{GENERAL_HELP}"
    ))]
    SessionFailed {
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
    SessionDeleted,

    #[error("Failed to watch preview session status: {0}")]
    #[diagnostic(help("{GENERAL_BUG}"))]
    WatchFailed(String),

    #[error("Preview environment creation timed out{}", format_preview_logs(logs))]
    #[diagnostic(help(
        "The preview pod did not become ready within the configured timeout. \
        You can increase the timeout with `feature.preview.creation_timeout_secs` in your config file. \
        Check the operator logs for more details.{GENERAL_HELP}"
    ))]
    Timeout {
        /// Output of the preview's pods as of the moment the CLI gave up.
        logs: Vec<PreviewPodLogs>,
    },

    #[error("Failed to list preview sessions: {0}")]
    #[diagnostic(help(
        "Please check that you have permissions to list PreviewSession resources \
        and that the operator CRD is installed.{GENERAL_HELP}"
    ))]
    ListFailed(String),

    #[error("Failed to read preview pod logs: {0}")]
    #[diagnostic(help(
        "The operator serves preview pod output at `previews/logs`. Check that you have `get` \
        on that subresource, and that the operator is running and healthy.{GENERAL_HELP}"
    ))]
    LogsFailed(String),

    #[error("Failed to delete preview session `{name}`: {reason}")]
    #[diagnostic(help("{GENERAL_HELP}"))]
    DeleteFailed { name: String, reason: String },

    #[error("Failed to delete preview sessions: {}", .0.join("; "))]
    #[diagnostic(help("{GENERAL_HELP}"))]
    DeletesFailed(Vec<String>),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Resources(Box<ResourcesError>),

    #[error("No manifests to compare")]
    #[diagnostic(help(
        "Pass manifest files or directories with `--resource <path>` or a Helm chart with \
         `--chart <path>`, or set `feature.preview.spec_resources` or `feature.preview.helm` \
         in your mirrord config."
    ))]
    ResourcesRequired,

    #[error(
        "`--resource` is not supported when the operator runs in management-only multi-cluster \
         mode"
    )]
    #[diagnostic(help(
        "The manifests are compared with the target's live objects using your credentials, in \
         the target's cluster. Start the preview without `--resource`, or against an operator in \
         the target's cluster.{GENERAL_HELP}"
    ))]
    ResourcesManagementOnly,

    #[error("No preview sessions found matching key `{0}`")]
    #[diagnostic(help("Use `mirrord preview status` to see available preview environments."))]
    NotFound(String),

    #[error("{} not found", .0.display())]
    #[diagnostic(help(
        "`mirrord preview up`, `mirrord preview sync`, `mirrord preview down` and `mirrord preview \
         wake` read the services from a mirrord-up.yaml. Pass another path with `-f <path>`, or \
         create one with `mirrord up init`."
    ))]
    UpFileNotFound(PathBuf),

    #[error(transparent)]
    #[diagnostic(transparent)]
    UpConfig(Box<UpError>),

    #[error(transparent)]
    #[diagnostic(transparent)]
    UpImages(PreviewImageError),

    #[error("no preview environment was started, the checks failed for: {}", .0.join(", "))]
    UpInvalid(Vec<String>),

    #[error("no key to find preview environments under")]
    #[diagnostic(help(
        "Without `--key` or `MIRRORD_KEY`, the key is the git branch, but on `main`, `master` or \
         without a branch `mirrord preview up` and `mirrord preview sync` use a random key. Pass \
         the key they printed with `--key <key>`."
    ))]
    FindableKeyRequired,

    #[error("preview environments didn't wake: {}", .0.join(", "))]
    #[diagnostic(help(
        "Run `mirrord preview status` to see the state of each preview, and `mirrord preview \
         logs` to read what its pods printed. A preview that wasn't ready in time may still \
         boot; run `mirrord preview wake` again with a longer `--timeout` to wait for it."
    ))]
    WakeFailed(Vec<String>),

    #[error(
        "the operator doesn't report how long a preview waits for its pods by default, so `mirrord \
         preview wake` can't tell how long to wait"
    )]
    #[diagnostic(help("Pass `--timeout <seconds>`.{GENERAL_HELP}"))]
    WakeTimeoutUnknown,

    #[error("preview environments failed to start for: {}", .0.join(", "))]
    #[diagnostic(help(
        "Run the command again with the same key. It replaces the session of every service."
    ))]
    UpFailed(Vec<String>),
}

#[derive(Debug, Error, Diagnostic)]
pub(crate) enum PreviewSyncError {
    #[error("{SYNC_FAILED}")]
    #[diagnostic(help("{SYNC_HELP}{GENERAL_HELP}"))]
    Connection(#[source] Box<PreviewSyncConnectionError>),

    #[error("{SYNC_FAILED}")]
    #[diagnostic(help("{SYNC_HELP}{GENERAL_HELP}"))]
    TaskFailed(#[source] tokio::task::JoinError),

    #[error("{SYNC_FAILED}")]
    #[diagnostic(help("{SYNC_HELP}{GENERAL_HELP}"))]
    WatchInitFailed(#[source] notify::Error),

    #[error("Failed to read `{}` to sync it into the preview environment", path.display())]
    #[diagnostic(help(
        "Check that you can read the files under the `sync` directory. A file that a tool removes \
        while the CLI reads it fails the read too, and running the command again syncs the \
        files.{GENERAL_HELP}"
    ))]
    ReadFailed {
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
    WatchFailed {
        path: PathBuf,
        #[source]
        error: notify::Error,
    },

    #[error("The `sync.prepare` command failed in the preview pod")]
    #[diagnostic(help(
        "The end of its output is above. Fix `sync.prepare.command`, or the files that it reads, \
        and run `mirrord preview sync` again.{GENERAL_HELP}"
    ))]
    PrepareFailed,

    #[error("{}", UnpairReason::Replaced)]
    #[diagnostic(help(
        "Only one CLI syncs into a preview environment at a time, and a newer CLI takes over \
        from an earlier one. This CLI stopped, and left the preview environment as it is.\
        {GENERAL_HELP}"
    ))]
    Replaced,

    #[error("The `sync` path `{}` is not a local directory", .0.display())]
    #[diagnostic(help(
        "`sync.files[].local` in `mirrord-up.yaml` is resolved against the directory that contains \
        the file.{GENERAL_HELP}"
    ))]
    LocalNotADirectory(PathBuf),

    #[error("A preview environment with `sync` can't start idle")]
    #[diagnostic(help(
        "The preview pod waits for the CLI to sync the local code, and an idle preview has no \
        pod to sync into. Remove `feature.preview.idle.start_idle`.{GENERAL_HELP}"
    ))]
    StartIdle,

    #[error("A preview environment with `sync` needs one replica, not {0}")]
    #[diagnostic(help(
        "Only one pod at a time can write the code volume. Set `feature.preview.replicas` to \
        1.{GENERAL_HELP}"
    ))]
    Replicas(i32),

    #[error("A preview environment with `sync` can't autoscale")]
    #[diagnostic(help(
        "Only one pod at a time can write the code volume, and an autoscaler would add pods. \
        Remove `feature.preview.autoscale` (mirrord.json) or the service's `preview.autoscale` \
        (mirrord-up.yaml).{GENERAL_HELP}"
    ))]
    Autoscale,

    #[error("A preview environment with `sync` can't target a CronJob")]
    #[diagnostic(help(
        "A CronJob creates its pods on a schedule, after the CLI has synced. Preview the CronJob \
        with `mirrord preview up` instead.{GENERAL_HELP}"
    ))]
    CronJobTarget,

    #[error("A preview environment with `sync` can't run on this multicluster operator")]
    #[diagnostic(help(
        "This primary operator doesn't relay the sync to the Default cluster, whose preview pod \
        runs the code, so the preview isn't created. Upgrade the operator of the primary and of \
        the Default cluster to the version that advertises multicluster code sync, or preview the \
        service with `mirrord preview up` instead.{GENERAL_HELP}"
    ))]
    MultiCluster,

    #[error("A preview environment with `sync` doesn't support a Windows client")]
    #[diagnostic(help(
        "Run `mirrord preview sync` on Linux or macOS, or preview the service with `mirrord \
        preview up` instead.{GENERAL_HELP}"
    ))]
    OnWindows,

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
    TriggeredByOutsideLocal(PathBuf),

    #[error("The settings of the service's preview with `sync` are invalid: {0}")]
    #[diagnostic(help("{GENERAL_HELP}"))]
    ConfigInvalid(#[source] PreviewSyncConfigError),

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
    Paused {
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
    NotReady {
        /// The operator's last answer, with its causes.
        reason: String,
        /// Output of the preview's pods as of the moment the CLI gave up.
        logs: Vec<PreviewPodLogs>,
    },

    #[error("preview environments failed to start for: {}", .0.join(", "))]
    #[diagnostic(help(
        "Run the command again with the same key. It reuses the session of a service when that \
         session is live, has the same settings and runs no image of its own, and replaces the \
         other sessions."
    ))]
    StartFailed(Vec<String>),
}

impl From<PreviewSyncError> for CliError {
    fn from(error: PreviewSyncError) -> Self {
        PreviewError::Sync(error).into()
    }
}

impl From<ResourcesError> for CliError {
    fn from(error: ResourcesError) -> Self {
        PreviewError::Resources(Box::new(error)).into()
    }
}

impl From<UpError> for CliError {
    fn from(error: UpError) -> Self {
        PreviewError::UpConfig(Box::new(error)).into()
    }
}

impl From<PreviewImageError> for CliError {
    fn from(error: PreviewImageError) -> Self {
        PreviewError::UpImages(error).into()
    }
}

impl From<PreviewSyncConnectionError> for CliError {
    fn from(error: PreviewSyncConnectionError) -> Self {
        PreviewSyncError::Connection(Box::new(error)).into()
    }
}

impl From<PreviewSyncConfigError> for CliError {
    fn from(error: PreviewSyncConfigError) -> Self {
        PreviewSyncError::ConfigInvalid(error).into()
    }
}

/// Failure category for telemetry. Error messages can contain project paths or pod output.
pub(super) fn failure_reason(error: &CliError) -> &'static str {
    let CliError::Preview(error) = error else {
        return "other_start_error";
    };
    match error {
        PreviewError::SessionFailed { .. } => "session_failed",
        PreviewError::SessionRejected(_) => "session_create_rejected",
        PreviewError::SessionDeleted => "session_deleted",
        PreviewError::Timeout { .. } => "start_timeout",
        PreviewError::WatchFailed(_) => "status_watch",
        PreviewError::DeleteFailed { .. } => "delete_previous_session",
        PreviewError::SecretMountFailed(_) => "secret_mount",
        PreviewError::Sync(error) => match error {
            PreviewSyncError::ReadFailed { .. } => "local_read",
            PreviewSyncError::WatchFailed { .. } | PreviewSyncError::WatchInitFailed(_) => {
                "file_watch"
            }
            PreviewSyncError::PrepareFailed => "prepare_failed",
            PreviewSyncError::Replaced => "sync_replaced",
            PreviewSyncError::Paused { .. } => "preview_paused",
            PreviewSyncError::NotReady { .. } => "start_timeout",
            PreviewSyncError::TaskFailed(_) => "sync_task_failed",
            PreviewSyncError::Connection(error) => match error.as_ref() {
                PreviewSyncConnectionError::Rejected(reason) => match reason {
                    RejectReason::StaleBase => "stale_base",
                    RejectReason::NotReady => "sidecar_not_ready",
                    RejectReason::Invalid(_) => "invalid_push",
                    RejectReason::Conflict(_) => "file_conflict",
                    RejectReason::Space => "volume_full",
                    RejectReason::Limit(_) => "push_limit",
                    RejectReason::Io(_) => "volume_io",
                },
                PreviewSyncConnectionError::WebSocket(_) | PreviewSyncConnectionError::Closed => {
                    "sync_connection"
                }
                PreviewSyncConnectionError::Decode(_)
                | PreviewSyncConnectionError::Unexpected(_) => "sync_protocol",
                PreviewSyncConnectionError::Operator(_) => "operator_stopped_sync",
                PreviewSyncConnectionError::Unpaired(_) => "unpaired",
                PreviewSyncConnectionError::RulesTooLarge(_) => "ignore_rules_limit",
            },
            _ => "other_start_error",
        },
        _ => "other_start_error",
    }
}

/// Renders captured preview pod output for the tail of an error message, empty when there is
/// nothing to show.
///
/// Pods that printed nothing are dropped: a header over an empty block reads like the log was
/// lost, when the point is that the container died before saying anything.
pub(super) fn format_preview_logs(logs: &[PreviewPodLogs]) -> String {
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
