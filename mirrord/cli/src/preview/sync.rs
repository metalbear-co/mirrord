//! Code sync for `mirrord preview sync`: makes a full push of the local directories of a
//! service's `sync` into its preview pod each time the operator pairs the CLI with the pod's
//! sidecar, and under `--watch` pushes each change in between. A full push sends the manifest of
//! each tree, then only the files that the volume lacks, and makes each `remote` a mirror of its
//! tree.

use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    io,
    ops::Not,
    path::{Component, Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

use http::StatusCode;
use mirrord_analytics::{Analytics, CollectAnalytics, SanitizedString};
use mirrord_config::target::Target;
use mirrord_operator::{
    client::{
        MaybeClientCert, OperatorApi,
        error::OperatorApiError,
        preview_sync::{
            PackedEntry, PreviewSyncConnection, PreviewSyncError as PreviewSyncConnectionError,
            RuleSources, SyncEvent, TreeListing, UpgradedConnection, pack_changes,
        },
    },
    crd::preview::{
        PreviewSyncConfig, PreviewSyncEntry, PreviewSyncPrepare, PreviewSyncRestart, PreviewSyncRun,
    },
    sync::{
        AppReport, ManifestPath, PrepareReport, PrepareState, PushMode, RejectReason,
        RejectReasonDiscriminants, SidecarState, SupervisorReport, UnpairReason,
        rules::IgnoreRules,
    },
};
use mirrord_progress::{Progress, ProgressTracker};
use mirrord_up::{
    AutoscaleOrigin, PrepareConfig, SubprocessCfg, SyncEntry, SyncRestart, SyncRunConfig,
};
use notify::{
    EventKind, RecommendedWatcher, RecursiveMode, Watcher,
    event::{MetadataKind, ModifyKind},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{Notify, watch},
};
use uuid::Uuid;

use super::error::{PreviewSyncError, failure_reason};
use crate::error::{CliError, CliResult};

// `mirrord preview sync` refuses to run on Windows, so its tests only run elsewhere.
#[cfg(all(test, unix))]
#[allow(clippy::indexing_slicing)]
// Tests read pushes with `entries[&index][path]`; a panic just fails the test.
mod tests;

/// How long the files must stay unchanged before `--watch` pushes them.
const WATCH_DEBOUNCE: Duration = Duration::from_millis(300);

/// The longest that `--watch` waits for the files to stay unchanged before it pushes anyway, so
/// that a process that keeps writing, such as a dev server's log, can't hold back every push.
const WATCH_MAX_DELAY: Duration = Duration::from_secs(2);

/// The code sync of a `mirrord preview sync` service: the `sync` entries that the CLI pushes, and
/// the sync settings of the session.
pub(super) struct ServiceSync {
    /// The `sync` entries of the service, by their index in `config.entries`.
    pub(super) entries: Vec<SyncEntry>,

    pub(super) config: PreviewSyncConfig,
}

impl ServiceSync {
    /// The code sync of `service`, or `None` when it has no `sync`.
    ///
    /// Translates each `sync.prepare.triggered_by` glob into the container, under the `remote` of
    /// the entry whose `local` holds it, and refuses the settings that a sync preview can't run,
    /// before anything changes in the cluster.
    pub(super) fn of_service(service: &SubprocessCfg) -> CliResult<Option<Self>> {
        let Some(sync) = &service.sync else {
            return Ok(None);
        };

        // A Windows tree has no Unix permissions, so a push would drop the executable bit of
        // every script, and the translated `triggered_by` globs would hold `\`, which the pod
        // doesn't read as a separator.
        if cfg!(windows) {
            return Err(PreviewSyncError::OnWindows.into());
        }

        // A session that starts idle has no pod to push into, and the pod that the first request
        // wakes would wait for a push that nobody sends.
        let preview = &service.config.feature.preview;
        if preview.idle.start_idle {
            return Err(PreviewSyncError::StartIdle.into());
        }

        // Only one pod at a time can write the code volume.
        if preview.replicas != 1 {
            return Err(PreviewSyncError::Replicas(preview.replicas).into());
        }
        // `common.preview.autoscale` speaks for every service, so a sync service drops it (see
        // `prepare_service`); only the service's own setting is a conflict the user has to fix.
        if preview.autoscale_range().is_some()
            && service.autoscale_origin == Some(AutoscaleOrigin::Service)
        {
            return Err(PreviewSyncError::Autoscale.into());
        }

        // A CronJob creates its pods on a schedule, after the CLI has pushed.
        if matches!(service.config.target.path, Some(Target::CronJob(_))) {
            return Err(PreviewSyncError::CronJobTarget.into());
        }

        let prepare = match &sync.prepare {
            None => None,
            Some(PrepareConfig {
                command,
                directory,
                triggered_by,
                persist,
            }) => {
                let triggered_by = triggered_by
                    .iter()
                    .map(|glob| {
                        container_glob(glob, &sync.files).ok_or_else(|| {
                            CliError::from(PreviewSyncError::TriggeredByOutsideLocal(glob.clone()))
                        })
                    })
                    .collect::<CliResult<_>>()?;

                Some(PreviewSyncPrepare {
                    command: command.clone(),
                    triggered_by,
                    persist: persist.clone(),
                    working_dir: directory.clone(),
                })
            }
        };

        let run = sync.run.as_ref().map(
            |SyncRunConfig {
                 command,
                 directory,
                 restart,
             }| PreviewSyncRun {
                command: command.clone(),
                working_dir: directory.clone(),
                restart: match restart {
                    SyncRestart::OnPrepare => PreviewSyncRestart::OnPrepare,
                    SyncRestart::OnSync => PreviewSyncRestart::OnSync,
                },
            },
        );

        let config = PreviewSyncConfig {
            entries: sync
                .files
                .iter()
                .map(|entry| PreviewSyncEntry {
                    remote: entry.remote.clone(),
                })
                .collect(),
            prepare,
            run,
        };
        config.check()?;

        Ok(Some(Self {
            entries: sync.files.clone(),
            config,
        }))
    }
}

/// The absolute glob in the container that matches what the local `glob` matches, or `None`
/// when `glob` doesn't lie under the `local` of any entry in `entries`. When the `local`s of
/// several entries hold `glob`, the deepest one decides, so that a glob under a nested entry
/// points into that entry's `remote`.
fn container_glob(glob: &Path, entries: &[SyncEntry]) -> Option<String> {
    let glob = lexically_normal(glob);

    entries
        .iter()
        .filter_map(|entry| {
            let local = lexically_normal(&entry.local);
            let under_local = glob.strip_prefix(&local).ok()?;

            // A glob equal to the `local` would match the `remote` directory itself, which a
            // push never changes.
            (under_local.as_os_str().is_empty().not())
                .then(|| (local.components().count(), &entry.remote, under_local))
        })
        .max_by_key(|(depth, _, _)| *depth)
        .map(|(_, remote, under_local)| format!("{remote}/{}", under_local.to_string_lossy()))
}

/// `path` without its `.` components, and with each `..` component removed together with the
/// component before it, without reading the file system.
fn lexically_normal(path: &Path) -> PathBuf {
    let mut normal = PathBuf::new();

    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normal.pop();
            }
            component => normal.push(component),
        }
    }

    normal
}

/// What tells the CLI that the preview pod is done with a push.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HandledBy {
    /// The supervisor that `spec.sync.run` starts reports it.
    Supervisor,

    /// Nothing in the pod reports it, so a push counts once the volume holds it.
    Volume,
}

/// What the sync of a session did so far, which `mirrord preview sync` reads while it waits for the
/// session, to tell progress from a stall.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct SyncActivity {
    /// The generation that the first push since the operator paired the CLI with the preview
    /// pod made, once the volume holds it. A new pairing can reach a new volume, such as an
    /// `emptyDir` of a replaced pod, whose generations start again, so each pairing has its own.
    pub(super) first_push: Option<u64>,

    /// Whether the sync does work whose length the CLI can't predict, during which no creation
    /// timeout runs: the sidecar waits for the code volume or copies the image's files to it,
    /// the CLI lists, hashes or packs the trees of a push, the push is being sent or applied, or
    /// `prepare` runs.
    pub(super) busy: bool,

    /// Counts the reports of progress: a new state of the sidecar, of `prepare` or of the app,
    /// a new handled push, and every applied push. A failed restart of the app isn't progress,
    /// because the supervisor retries it for as long as the app fails to start.
    pub(super) progress: u64,

    /// The generation of the last push that the preview pod acted on: from the supervisor's last
    /// report, or, in a pod without a supervisor, the last push that the volume holds. Once it
    /// reaches `first_push`, the pod is done with the first push.
    pub(super) handled: Option<u64>,

    /// Whether the supervisor's last report says that the last `prepare` failed.
    pub(super) prepare_failed: bool,

    /// Whether the operator unpaired the CLI because a `mirrord exec` session paused the
    /// preview, so the preview pod applies no push until that session ends.
    pub(super) paused: bool,

    /// The operator's answer that the sync isn't ready yet (see [`Stop::NotReady`]) while it is
    /// the latest thing the operator answered, so that a start that times out says why. A
    /// connection the operator takes, or a failure of another kind, clears it.
    pub(super) not_ready: Option<String>,

    /// Pushes acknowledged by the sidecar, including the initial push.
    pub(super) applied_pushes: u64,

    /// Failed attempts by reason, including attempts that the driver retries.
    pub(super) push_failures: BTreeMap<&'static str, u32>,
}

#[derive(Default)]
pub(super) struct ServiceAnalytics {
    pub(super) preview_key_identifier: Option<SanitizedString>,
    pub(super) preview_id: Option<Uuid>,
    pub(super) reused: Option<bool>,
    pub(super) start_failure: Option<&'static str>,
    pub(super) watch_failure: Option<&'static str>,
    /// SyncDriver --sync activity, push counts and failures--> preview_up telemetry.
    pub(super) activity_rx: Option<watch::Receiver<SyncActivity>>,
}

impl ServiceAnalytics {
    pub(super) fn push_count(&self) -> u64 {
        self.activity_rx
            .as_ref()
            .map_or(0, |activity| activity.borrow().applied_pushes)
    }
}

impl CollectAnalytics for &ServiceAnalytics {
    fn collect_analytics(&self, analytics: &mut Analytics) {
        if let Some(identifier) = &self.preview_key_identifier {
            analytics.add("preview_key_identifier", identifier.clone());
        }
        if let Some(id) = self.preview_id {
            analytics.add("preview_id", id);
        }
        if let Some(reused) = self.reused {
            analytics.add("reused", reused);
        }
        if let Some(reason) = self.start_failure {
            analytics.add(
                "start_failure_reason",
                SanitizedString::new_plaintext(reason),
            );
        }
        if let Some(reason) = self.watch_failure {
            analytics.add(
                "watch_failure_reason",
                SanitizedString::new_plaintext(reason),
            );
        }
        if let Some(activity_rx) = &self.activity_rx {
            let activity = activity_rx.borrow();
            analytics.add("push_count", activity.applied_pushes);
            if !activity.push_failures.is_empty() {
                let mut failures = Analytics::default();
                for (reason, count) in &activity.push_failures {
                    failures.add(reason, *count);
                }
                analytics.add("push_failures", failures);
            }
        }
    }
}

/// Opens a sync connection of the session, as many times as the sync needs one. A failure says
/// whether a new connection may succeed ([`Stop::Disconnected`], [`Stop::NotReady`]) or not
/// ([`Stop::Fatal`]).
pub(super) type Connect<S> = Box<
    dyn FnMut() -> Pin<Box<dyn Future<Output = Result<PreviewSyncConnection<S>, Stop>> + Send>>
        + Send,
>;

/// The first wait before connecting again under `--watch` (and `mirrord preview wake`) after the
/// connection to the operator broke.
pub(super) const RECONNECT_DELAY: Duration = Duration::from_secs(1);

/// How often the sync asks again while the operator answers that it isn't ready yet (see
/// [`Stop::NotReady`]). A fixed poll, not the growing wait of a broken connection: the answer
/// usually clears a few seconds after the session is created, and the creation timeout (60 s by
/// default) has to leave room for more than a handful of attempts.
const NOT_READY_POLL: Duration = Duration::from_secs(2);

/// The longest wait before connecting again, which the wait doubles up to.
pub(super) const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(30);

/// The code sync of one service of `mirrord preview sync`: connects to the session's `sync`
/// websocket, pushes the service's `sync` entries whenever the operator pairs the connection with
/// the preview pod's sidecar, and with `--watch` pushes every change in between.
///
/// A push that fails with an I/O error is retried once, with a new connection and a full push,
/// and a rejection that would repeat fails the sync right away. A broken connection to the
/// operator is retried once too, and under `--watch` again and again, with a growing wait, for as
/// long as the run lasts. A connection that the operator answers with "not ready yet" (a 503
/// `Status`), such as a multi-cluster primary whose default cluster has no copy of the preview for
/// a moment, is made again every [`NOT_READY_POLL`] in every mode, which the creation timeout
/// bounds during the start. The one retry becomes available again once a push is applied.
///
/// `S` is the stream under the connection's websocket, which tests replace.
pub(super) struct SyncDriver<S> {
    /// The `sync` entries of the service, by their index in the session's `spec.sync`.
    entries: Arc<[SyncEntry]>,

    connect: Connect<S>,

    /// Watches the entries' trees under `--watch`. Each listing starts watching a directory
    /// right before it reads it, so the watch sees every change that the listing doesn't hold.
    watcher: Option<TreeWatcher>,

    activity: watch::Sender<SyncActivity>,
    progress: ProgressTracker,

    /// What tells the CLI that the preview pod is done with a push.
    handled_by: HandledBy,

    /// The id of the next push. The ids of one CLI start at a random number, so that they
    /// don't repeat the ids of an earlier CLI, whose pushes the operator and the sidecar may
    /// still hold when this one takes over.
    next_push_id: u64,

    pairing: Pairing,

    /// The generation that the volume holds after this CLI's last push, which an incremental
    /// push builds on.
    generation: Option<u64>,

    /// Where each entry's rules come from, found by the first listing.
    sources: Option<Arc<[RuleSources]>>,

    /// The rules of each entry's last full push, which its incremental pushes apply too, and
    /// which keep the watcher's ignored paths out of a push.
    rules: Arc<[IgnoreRules]>,

    /// The files outside the trees that the rules came from or could come from.
    rule_files: BTreeSet<PathBuf>,

    sidecar: Option<SidecarState>,
    supervisor: SupervisorReport,

    /// Whether the CLI is busy with a push, from the listing of its trees to the sidecar's answer.
    pushing: bool,

    /// Last generation in the current pairing whose supervisor `PrepareState::Failed` report has
    /// already been counted in `push_failures`, so repeated supervisor reports don't double-count.
    recorded_prepare_failure: Option<u64>,

    /// wait_until_started --signal to hold the connection without pushing or reconnecting--> SyncDriver.
    hold_rx: Option<watch::Receiver<bool>>,
}

/// Whether the operator pairs the connection with the preview pod's sidecar, so that the CLI can
/// push.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pairing {
    /// Waiting for `Paired`: the first one, or the next one after the operator unpaired the
    /// connection because the sidecar went.
    Waiting,

    /// Waiting for `Paired` after a `mirrord exec` session paused the preview, which ends when
    /// that session ends.
    Paused,

    /// Waiting for `Paired` while the preview is idle. The first change asks for a wake.
    Idle,

    /// Waiting for `Paired` after asking the operator to wake the idle preview.
    Waking,

    Paired,
}

/// How a push ended, when it didn't stop the sync.
enum Pushed {
    /// The sidecar applied the push, and the volume holds this generation.
    Applied(u64),

    /// The sidecar rejected an incremental push because the volume holds another generation
    /// than the one it built on, so only a full push makes it a mirror again.
    StaleBase,

    /// The operator unpaired the connection before the sidecar answered, so the sidecar may or
    /// may not have applied the push, and the CLI pushes in full after the next `Paired`.
    Unpaired(UnpairReason),
}

/// Why the sync stopped.
pub(super) enum Stop {
    /// The connection to the operator broke, or couldn't be made.
    Disconnected(Box<CliError>),

    /// The operator answered that what the sync needs isn't there yet (503 with a `Status` body),
    /// such as a multi-cluster primary whose default cluster has no copy of the preview for a
    /// moment after the session was created. Connecting again is how the sync waits for it.
    NotReady(Box<CliError>),

    /// A failure that a retry may not repeat: the sidecar failed to apply a push with an I/O
    /// error or wasn't ready for it, or the CLI couldn't list or pack a tree.
    Transient(Box<CliError>),

    /// An error that would repeat, so the sync fails right away.
    Fatal(Box<CliError>),
}

impl From<PreviewSyncConnectionError> for Stop {
    fn from(error: PreviewSyncConnectionError) -> Self {
        match error {
            PreviewSyncConnectionError::WebSocket(_) | PreviewSyncConnectionError::Closed => {
                Stop::Disconnected(Box::new(error.into()))
            }
            PreviewSyncConnectionError::Rejected(RejectReason::Io(_) | RejectReason::NotReady) => {
                Stop::Transient(Box::new(error.into()))
            }
            PreviewSyncConnectionError::Unpaired(UnpairReason::Replaced) => {
                Stop::Fatal(Box::new(CliError::from(PreviewSyncError::Replaced)))
            }
            error => Stop::Fatal(Box::new(error.into())),
        }
    }
}

impl From<OperatorApiError> for Stop {
    /// Why connecting to the operator failed with `error`. Retrying a refusal (see [`refused`])
    /// would only hide the reason, and during the start it would count as no progress, so the
    /// start would fail with a timeout.
    fn from(error: OperatorApiError) -> Self {
        let refused = refused(&error);
        let not_ready = not_ready(&error);

        let error = Box::new(error.into());
        if refused {
            Stop::Fatal(error)
        } else if not_ready {
            Stop::NotReady(error)
        } else {
            Stop::Disconnected(error)
        }
    }
}

/// Whether the operator answered that the sync isn't ready yet: a 503 with a `Status` body. The
/// API server answers a plain-text 503 itself while the operator's pod restarts or its APIService
/// has no endpoints, which reaches the CLI as a bare refused upgrade and is a broken connection
/// like any other.
fn not_ready(error: &OperatorApiError) -> bool {
    matches!(
        error,
        OperatorApiError::KubeError {
            error: kube::Error::Api(status),
            ..
        } if status.code == StatusCode::SERVICE_UNAVAILABLE.as_u16()
    )
}

/// Whether opening a preview's websocket failed with an answer that no new connection changes.
/// A 4xx answer refuses it: a session that is gone (404) or that doesn't run (409), a user without
/// a certificate, a license or a seat that the operator refuses, or a role without the
/// subresource. A request timeout (408) and a rate limit (429) may pass, as may every other
/// failure, such as an operator that restarts.
pub(super) fn refused(error: &OperatorApiError) -> bool {
    matches!(
        error,
        OperatorApiError::KubeError {
            error: kube::Error::Api(status),
            ..
        } if StatusCode::from_u16(status.code).is_ok_and(|code| code.is_client_error()
            && code != StatusCode::REQUEST_TIMEOUT
            && code != StatusCode::TOO_MANY_REQUESTS)
    )
}

impl SyncDriver<UpgradedConnection> {
    /// The driver of the sync of the session `name` in `namespace`, which pushes `entries`, the
    /// service's `sync` entries in the order of the session's `spec.sync`, into a pod that reports
    /// on a push as `handled_by` says. With `watch_files`, it creates the watcher here, and each
    /// listing then watches the directories that it reads.
    pub(super) fn new(
        operator_api: Arc<OperatorApi<MaybeClientCert>>,
        namespace: String,
        name: String,
        entries: Vec<SyncEntry>,
        handled_by: HandledBy,
        watch_files: bool,
        progress: ProgressTracker,
    ) -> CliResult<(Self, watch::Receiver<SyncActivity>)> {
        let connect: Connect<UpgradedConnection> = Box::new(move || {
            let operator_api = operator_api.clone();
            let namespace = namespace.clone();
            let name = name.clone();
            Box::pin(async move {
                operator_api
                    .connect_preview_sync(&namespace, &name)
                    .await
                    .map_err(Stop::from)
            })
        });

        Self::with_connect(connect, entries.into(), handled_by, watch_files, progress)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> SyncDriver<S> {
    fn with_connect(
        connect: Connect<S>,
        entries: Arc<[SyncEntry]>,
        handled_by: HandledBy,
        watch_files: bool,
        progress: ProgressTracker,
    ) -> CliResult<(Self, watch::Receiver<SyncActivity>)> {
        // `mirrord-up.yaml` can name an entry's directory through `..` or a symlink, but the
        // FSEvents watcher of macOS reports each path as it is on disk, and `Changes::merge`
        // must find the entry that holds it.
        let entries = entries
            .iter()
            .map(|entry| {
                let local = dunce::canonicalize(&entry.local)
                    .map_err(|error| read_failed(&entry.local, error))?;
                Ok(SyncEntry {
                    local,
                    ..entry.clone()
                })
            })
            .collect::<CliResult<Vec<_>>>()?
            .into();
        let watcher = watch_files.then(TreeWatcher::new).transpose()?;
        let (activity, activity_rx) = watch::channel(SyncActivity::default());

        let driver = Self {
            entries,
            connect,
            watcher,
            activity,
            progress,
            handled_by,
            next_push_id: rand::random(),
            pairing: Pairing::Waiting,
            generation: None,
            sources: None,
            rules: Arc::new([]),
            rule_files: BTreeSet::new(),
            sidecar: None,
            supervisor: SupervisorReport::default(),
            pushing: false,
            recorded_prepare_failure: None,
            hold_rx: None,
        };

        Ok((driver, activity_rx))
    }

    /// Once `hold_rx` becomes `true`, keep the current websocket open without sending further
    /// pushes or reconnecting if it drops.
    pub(super) fn with_hold(mut self, hold_rx: watch::Receiver<bool>) -> Self {
        self.hold_rx = Some(hold_rx);
        self
    }

    fn is_held(&self) -> bool {
        self.hold_rx
            .as_ref()
            .is_some_and(|hold_rx| *hold_rx.borrow())
    }

    /// Syncs until the sync fails, or until another CLI takes it over, which fails it with
    /// [`PreviewSyncError::Replaced`], and returns the error. It never ends on its own: the
    /// caller drops it once it no longer needs the sync, such as when the session is ready and the
    /// run has no `--watch`.
    pub(super) async fn run(mut self) -> CliError {
        let mut may_retry = true;
        let mut reconnect_delay = RECONNECT_DELAY;

        loop {
            if self.is_held() {
                std::future::pending::<()>().await;
            }
            let applied_before = self.activity.borrow().applied_pushes;
            let connected = (self.connect)().await;
            // A connection the operator takes, or a failure of another kind, ends the wait for the
            // operator, so a start that times out later doesn't name an answer that no longer
            // holds. `serve` never ends with `NotReady`.
            if matches!(connected, Err(Stop::NotReady(_))).not() {
                self.activity
                    .send_if_modified(|activity| activity.not_ready.take().is_some());
            }
            let stop = match connected {
                Ok(connection) => self.serve(connection).await,
                Err(stop) => stop,
            };

            if self.is_held() {
                std::future::pending::<()>().await;
            }

            // What the connection reported about the preview pod may no longer hold, such as an
            // `prepare` that ran, which would keep the creation timeout stopped while the CLI
            // can't hear of its end.
            self.sidecar = None;
            self.supervisor = SupervisorReport::default();
            self.pushing = false;
            self.publish(false);

            if self.activity.borrow().applied_pushes > applied_before {
                may_retry = true;
                reconnect_delay = RECONNECT_DELAY;
            }

            match stop {
                // A multi-cluster primary can't relay the sync until the preview's copy is on the
                // default cluster, moments after the session is created, and under `--watch` an
                // operator restart or upgrade breaks the connection at any time. Connecting again
                // counts as no progress, so the creation timeout still bounds a start whose
                // operator never gets ready.
                Stop::NotReady(error) => {
                    self.wait_until_ready(&error).await;
                }
                Stop::Disconnected(error) if self.watcher.is_some() => {
                    self.progress.warning(&format!(
                        "{}; reconnecting in {} seconds to sync the code again",
                        with_causes(&error),
                        reconnect_delay.as_secs()
                    ));
                    tokio::time::sleep(reconnect_delay).await;
                    reconnect_delay = (reconnect_delay * 2).min(MAX_RECONNECT_DELAY);
                }
                Stop::Disconnected(error) | Stop::Transient(error) if may_retry => {
                    may_retry = false;
                    self.progress.warning(&format!(
                        "{}; reconnecting to sync the code again",
                        with_causes(&error)
                    ));
                }
                Stop::Disconnected(error) | Stop::Transient(error) | Stop::Fatal(error) => {
                    return *error;
                }
            }
        }
    }

    /// Says why the sync asks again the first time the operator answers that it isn't ready, and
    /// whenever the answer changes, records it for a start that times out, and waits
    /// [`NOT_READY_POLL`]. Takes `&mut self` because the driver's future is spawned, and `&Self`
    /// isn't `Send`: [`Connect`] is `Send` but not `Sync`.
    async fn wait_until_ready(&mut self, error: &CliError) {
        let reason = with_causes(error);
        let changed = self.activity.send_if_modified(|activity| {
            if activity.not_ready.as_ref() == Some(&reason) {
                return false;
            }
            activity.not_ready = Some(reason.clone());
            true
        });
        if changed {
            self.progress.warning(&format!(
                "{reason}; asking again every {} seconds until the operator takes the sync",
                NOT_READY_POLL.as_secs()
            ));
        }
        tokio::time::sleep(NOT_READY_POLL).await;
    }

    /// Serves one connection: makes a full push whenever the operator pairs it, and with
    /// `--watch` pushes the changes in between. Returns why it stopped.
    async fn serve(&mut self, mut connection: PreviewSyncConnection<S>) -> Stop {
        let mut pending = Changes::default();
        self.pairing = Pairing::Waiting;
        self.recorded_prepare_failure = None;
        self.activity
            .send_if_modified(|activity| activity.first_push.take().is_some());

        loop {
            if self.is_held() {
                // Keep polling the websocket so protocol pings are answered while the run finishes,
                // without pushing on subsequent pairings or reconnecting on close.
                while connection.next_event().await.is_ok() {}
                return Stop::Disconnected(Box::new(CliError::from(
                    PreviewSyncConnectionError::Closed,
                )));
            }

            let held = async {
                match &mut self.hold_rx {
                    Some(hold_rx) => {
                        if hold_rx.wait_for(|&held| held).await.is_ok() {
                            return;
                        }
                        std::future::pending().await
                    }
                    None => std::future::pending().await,
                }
            };
            let batch = async {
                match &mut self.watcher {
                    Some(watcher) => watcher.next_batch().await,
                    None => std::future::pending().await,
                }
            };

            let result = tokio::select! {
                biased;
                _ = held => continue,
                event = connection.next_event() => match event {
                    Ok(SyncEvent::Paired { .. }) => {
                        self.pairing = Pairing::Paired;
                        pending = Changes::default();
                        self.push_full(&mut connection, None).await
                    }
                    Ok(SyncEvent::Unpaired(UnpairReason::Replaced)) => {
                        return Stop::Fatal(Box::new(CliError::from(PreviewSyncError::Replaced)));
                    }
                    Ok(SyncEvent::Unpaired(reason)) => {
                        self.unpaired(reason);
                        Ok(())
                    }
                    Ok(event) => {
                        self.observe(&event);
                        Ok(())
                    }
                    Err(error) => Err(error.into()),
                },
                batch = batch => {
                    pending.merge(batch, &self.entries, &self.rule_files, &self.rules);

                    match self.pairing {
                        Pairing::Paired if pending.is_empty().not() => {
                            let changes = std::mem::take(&mut pending);
                            self.push_changes(&mut connection, changes, &mut pending).await
                        }
                        Pairing::Idle if pending.is_empty().not() => {
                            self.pairing = Pairing::Waking;
                            self.progress.info("waking the idle preview to sync the change");
                            connection.wake().await.map_err(Stop::from)
                        }
                        // The next `Paired` brings a full push, which holds these changes.
                        _ => Ok(()),
                    }
                }
            };

            if let Err(stop) = result {
                return stop;
            }
        }
    }

    /// Makes a full push of every entry, which makes each `remote` a mirror of its tree.
    ///
    /// When the trees can't be listed or packed, such as a file that the CLI can't read, the
    /// sync stops, unless changes started the push: then `pending` turns into a full push,
    /// which the next change starts, so that a file that a tool keeps unreadable for a while
    /// doesn't end `--watch`.
    async fn push_full(
        &mut self,
        connection: &mut PreviewSyncConnection<S>,
        pending: Option<&mut Changes>,
    ) -> Result<(), Stop> {
        self.set_pushing(true);
        let result = self.full_push(connection, pending).await;
        if let Err(Stop::Fatal(error) | Stop::Transient(error) | Stop::Disconnected(error)) =
            &result
        {
            self.record_push_failure(failure_reason(error));
        }
        self.set_pushing(false);
        result
    }

    /// The steps of [`Self::push_full`], which the CLI is busy with as a whole: the listing and
    /// the hashing of a large tree take as long as sending it.
    async fn full_push(
        &mut self,
        connection: &mut PreviewSyncConnection<S>,
        pending: Option<&mut Changes>,
    ) -> Result<(), Stop> {
        let entries = self.entries.clone();
        let sources = self.sources.clone();
        let listed = match self
            .pack_blocking(move |watcher| list_entries(&entries, sources, watcher))
            .await?
        {
            Ok(listed) => listed,
            Err(error) => return self.failed_to_read_trees(error, pending),
        };

        self.sources = Some(listed.sources);
        self.rules = listed.rules.into();
        self.rule_files = listed.rule_files;

        // The push only carries the paths that the sidecar wants after it compared the
        // manifests with the volume, so a push after a pairing or a rule change sends little
        // when the volume already holds most of the tree.
        let push_id = self.take_push_id();
        let wanted = connection
            .exchange_manifest(push_id, listed.manifests, |event| self.observe(&event))
            .await;
        let mut wanted = match wanted {
            Ok(wanted) => wanted,
            Err(error @ PreviewSyncConnectionError::Unpaired(reason))
                if reason != UnpairReason::Replaced =>
            {
                self.record_push_failure((&error).into());
                self.unpaired(reason);
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        };

        let entries = self.entries.clone();
        let listings = listed.listings;
        let packed = self
            .pack_blocking(move |_| {
                listings
                    .iter()
                    .zip(entries.iter())
                    .enumerate()
                    .map(|(index, (listing, entry))| {
                        let wanted = wanted.remove(&(index as u32)).unwrap_or_default();
                        listing
                            .pack_wanted(index as u32, &entry.local, &wanted)
                            .map_err(|error| {
                                CliError::from(PreviewSyncError::ReadFailed {
                                    path: entry.local.clone(),
                                    error,
                                })
                            })
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .await?;
        let packed = match packed {
            Ok(packed) => packed,
            Err(error) => return self.failed_to_read_trees(error, pending),
        };

        match self
            .send_push(connection, push_id, PushMode::Full, packed)
            .await?
        {
            Pushed::Applied(generation) => {
                if self.activity.borrow().first_push.is_none() {
                    self.activity
                        .send_modify(|activity| activity.first_push = Some(generation));
                }
                Ok(())
            }
            Pushed::Unpaired(reason) => {
                self.unpaired(reason);
                Ok(())
            }
            // A full push builds on no generation.
            Pushed::StaleBase => {
                Err(PreviewSyncConnectionError::Rejected(RejectReason::StaleBase).into())
            }
        }
    }

    /// What a full push does when it can't list or pack the trees, as [`Self::push_full`] says:
    /// stops the sync, or turns `pending` into a full push that the next change starts.
    fn failed_to_read_trees(
        &mut self,
        error: CliError,
        pending: Option<&mut Changes>,
    ) -> Result<(), Stop> {
        match pending {
            Some(pending) => {
                self.record_push_failure(failure_reason(&error));
                self.progress.warning(&with_causes(&error));
                pending.full = true;
                Ok(())
            }
            None => Err(Stop::Transient(Box::new(error))),
        }
    }

    /// Pushes `changes`: incrementally when the rules still hold and the volume holds this
    /// CLI's last push, and with a full push otherwise. When the changes can't be packed, such as
    /// a file that a tool removes while the CLI reads it, they turn `pending` into a full push,
    /// which the next change starts.
    async fn push_changes(
        &mut self,
        connection: &mut PreviewSyncConnection<S>,
        changes: Changes,
        pending: &mut Changes,
    ) -> Result<(), Stop> {
        self.set_pushing(true);
        let result = self.changes_push(connection, changes, pending).await;
        if let Err(Stop::Fatal(error) | Stop::Transient(error) | Stop::Disconnected(error)) =
            &result
        {
            self.record_push_failure(failure_reason(error));
        }
        self.set_pushing(false);
        result
    }

    /// The steps of [`Self::push_changes`], which the CLI is busy with as a whole.
    async fn changes_push(
        &mut self,
        connection: &mut PreviewSyncConnection<S>,
        changes: Changes,
        pending: &mut Changes,
    ) -> Result<(), Stop> {
        let Some(base_generation) = self.generation.filter(|_| changes.full.not()) else {
            return self.full_push(connection, Some(pending)).await;
        };

        let entries = self.entries.clone();
        let rules = self.rules.clone();
        let packed = self
            .pack_blocking(move |watcher| pack_all_changes(&entries, &rules, &changes, watcher))
            .await?;

        let packed = match packed {
            Ok(Some(packed)) => packed,
            // A change touched the rules.
            Ok(None) => return self.full_push(connection, Some(pending)).await,
            Err(error) => {
                self.record_push_failure(failure_reason(&error));
                self.progress.warning(&with_causes(&error));
                pending.full = true;
                return Ok(());
            }
        };

        if packed.is_empty() {
            return Ok(());
        }

        let push_id = self.take_push_id();
        let mode = PushMode::Incremental { base_generation };
        match self.send_push(connection, push_id, mode, packed).await? {
            Pushed::Applied(_) => Ok(()),
            Pushed::StaleBase => {
                self.record_push_failure(RejectReasonDiscriminants::StaleBase.into());
                self.full_push(connection, Some(pending)).await
            }
            Pushed::Unpaired(reason) => {
                self.unpaired(reason);
                Ok(())
            }
        }
    }

    /// Runs `pack` on a blocking thread with the watcher lent to it, so that it can start
    /// watching each directory right before it reads it.
    async fn pack_blocking<T: Send + 'static>(
        &mut self,
        pack: impl FnOnce(Option<&mut DirectoryWatcher>) -> T + Send + 'static,
    ) -> Result<T, Stop> {
        let mut watcher = self.watcher.as_mut().map(TreeWatcher::take);

        let (watcher, result) = tokio::task::spawn_blocking(move || {
            let result = pack(watcher.as_mut());
            (watcher, result)
        })
        .await
        .map_err(|error| Stop::Fatal(Box::new(PreviewSyncError::TaskFailed(error).into())))?;

        if let (Some(tree_watcher), Some(watcher)) = (&mut self.watcher, watcher) {
            tree_watcher.put_back(watcher);
        }

        Ok(result)
    }

    /// Takes the id of the next push.
    fn take_push_id(&mut self) -> u64 {
        let push_id = self.next_push_id;
        self.next_push_id = self.next_push_id.wrapping_add(1);
        push_id
    }

    /// Whether the CLI is busy with a push, which keeps the creation timeout from running.
    fn set_pushing(&mut self, pushing: bool) {
        self.pushing = pushing;
        self.publish(false);
    }

    /// Sends `packed` as the push `push_id` in `mode`.
    async fn send_push(
        &mut self,
        connection: &mut PreviewSyncConnection<S>,
        push_id: u64,
        mode: PushMode,
        packed: Vec<PackedEntry>,
    ) -> Result<Pushed, Stop> {
        let result = connection
            .push(push_id, mode, packed, |event| self.observe(&event))
            .await;
        // Without a supervisor, the applied generation is what `publish` reports as handled.
        if let Ok(generation) = &result {
            self.generation = Some(*generation);
            self.activity
                .send_modify(|activity| activity.applied_pushes += 1);
        }
        self.publish(result.is_ok());

        let generation = match result {
            Ok(generation) => generation,
            Err(PreviewSyncConnectionError::Rejected(RejectReason::StaleBase)) => {
                return Ok(Pushed::StaleBase);
            }
            Err(error @ PreviewSyncConnectionError::Unpaired(reason))
                if reason != UnpairReason::Replaced =>
            {
                self.record_push_failure((&error).into());
                return Ok(Pushed::Unpaired(reason));
            }
            Err(error) => return Err(error.into()),
        };

        self.progress
            .info(&format!("synced the local code (generation {generation})"));

        Ok(Pushed::Applied(generation))
    }

    fn record_push_failure(&self, reason: &'static str) {
        self.activity.send_modify(|activity| {
            let count = activity.push_failures.entry(reason).or_default();
            *count = count.saturating_add(1);
        });
    }

    /// Waits for the next `Paired` after the operator unpaired the connection for `reason`.
    /// The supervisor's last report described a pod that may be gone, so it no longer counts,
    /// and neither does the first push of the pairing that ended.
    fn unpaired(&mut self, reason: UnpairReason) {
        self.pairing = match reason {
            UnpairReason::Idle => Pairing::Idle,
            UnpairReason::Paused => Pairing::Paused,
            _ => Pairing::Waiting,
        };
        self.supervisor = SupervisorReport::default();
        self.recorded_prepare_failure = None;
        self.activity
            .send_modify(|activity| activity.first_push = None);
        self.publish(false);
        self.progress
            .info(&format!("waiting to sync again: {reason}"));
    }

    /// Reports `event`, and records what it says about the preview pod's work.
    fn observe(&mut self, event: &SyncEvent) {
        let progressed = match event {
            SyncEvent::Sidecar(state) => {
                if self.sidecar.as_ref() == Some(state) {
                    return;
                }
                self.progress.info(&format!("sync sidecar: {state}"));
                self.sidecar = Some(state.clone());

                // The supervisor's last report described a pod that may be gone.
                if *state == SidecarState::Disconnected {
                    self.supervisor = SupervisorReport::default();
                }
                true
            }
            SyncEvent::Supervisor(report) => {
                if *report == self.supervisor {
                    return;
                }
                if report.prepare != self.supervisor.prepare
                    && let Some(message) =
                        describe_prepare(&report.prepare, report.prepare.error.as_deref())
                {
                    self.progress.info(&message);
                }
                if report.app.state != self.supervisor.app.state {
                    self.progress
                        .info(&format!("app: {}", describe_app(&report.app)));
                }

                // A failed restart only counts up the app's restarts.
                let progressed = report.prepare.state != self.supervisor.prepare.state
                    || report.app.state != self.supervisor.app.state
                    || report.handled != self.supervisor.handled;
                self.supervisor = report.clone();
                if report.prepare.state == PrepareState::Failed
                    && let Some(handled) = report.handled
                    && self
                        .activity
                        .borrow()
                        .first_push
                        .is_some_and(|first| handled >= first)
                    && self.recorded_prepare_failure != Some(handled)
                {
                    self.recorded_prepare_failure = Some(handled);
                    self.record_push_failure(PreviewSyncError::PrepareFailed.into());
                }
                progressed
            }
            SyncEvent::Paired { .. } | SyncEvent::Unpaired(_) => return,
        };

        self.publish(progressed);
    }

    /// Publishes whether the preview pod is busy, and with `progressed` counts one more report
    /// of progress.
    fn publish(&self, progressed: bool) {
        let busy = self.pushing
            || self.supervisor.prepare.state == PrepareState::Running
            || matches!(
                self.sidecar,
                Some(SidecarState::WaitingForVolume | SidecarState::Seeding)
            );

        self.activity.send_modify(|activity| {
            activity.busy = busy;
            activity.handled = match self.handled_by {
                HandledBy::Supervisor => self.supervisor.handled,
                HandledBy::Volume => self.generation,
            };
            activity.prepare_failed = self.supervisor.prepare.state == PrepareState::Failed;
            activity.paused = self.pairing == Pairing::Paused;
            if progressed {
                activity.progress += 1;
            }
        });
    }
}

/// The listed entries of a full push, with what the push and the incremental pushes after it
/// need.
struct FullListing {
    /// The listing of each entry.
    listings: Vec<TreeListing>,

    /// The manifest of each entry's tree, with the entry's index.
    manifests: Vec<(u32, Vec<ManifestPath>)>,

    /// Where each entry's rules come from.
    sources: Arc<[RuleSources]>,

    /// The rules of each entry.
    rules: Vec<IgnoreRules>,

    /// The files outside the trees that the rules came from or could come from.
    rule_files: BTreeSet<PathBuf>,
}

/// Lists every entry and makes its manifest. Finds where each entry's rules come from, unless
/// `sources` holds them from an earlier listing. Starts watching each directory before it reads
/// it.
fn list_entries(
    entries: &[SyncEntry],
    sources: Option<Arc<[RuleSources]>>,
    mut watcher: Option<&mut DirectoryWatcher>,
) -> CliResult<FullListing> {
    let sources = match sources {
        Some(sources) => sources,
        None => entries
            .iter()
            .map(|entry| {
                RuleSources::new(&entry.local).map_err(|error| read_failed(&entry.local, error))
            })
            .collect::<Result<Vec<_>, _>>()?
            .into(),
    };
    let mut listings = Vec::with_capacity(entries.len());
    let mut manifests = Vec::with_capacity(entries.len());
    let mut rules = Vec::with_capacity(entries.len());
    let mut rule_files = BTreeSet::new();

    for (index, (entry, entry_sources)) in entries.iter().zip(sources.iter()).enumerate() {
        let failed = |error| read_failed(&entry.local, error);
        let watch_failed = |error| {
            CliError::from(PreviewSyncError::WatchFailed {
                path: entry.local.clone(),
                error,
            })
        };

        // A watch follows its directory, so only a watch of the parent reports a directory that
        // replaces the entry's own, such as one renamed into its place.
        if let Some(watcher) = watcher.as_deref_mut() {
            if let Some(parent) = entry.local.parent() {
                watcher.watch_directory(parent).map_err(watch_failed)?;
            }
            watcher.watch_tree(&entry.local).map_err(watch_failed)?;
        }

        let listing = TreeListing::new_watching(entry_sources, &entry.ignore, &mut |directory| {
            watcher.as_deref_mut().map_or(Ok(()), |watcher| {
                watcher.watch_directory(directory).map_err(io::Error::other)
            })
        })
        .map_err(failed)?;

        if let Some(watcher) = watcher.as_deref_mut() {
            // A change to a file that the rules come from, or could come from, changes the
            // rules, so its directory is watched too. Only the file's own events count (see
            // `Changes::merge`).
            for file in listing.rule_files() {
                if let Some(directory) = file.parent() {
                    watcher.watch_directory(directory).map_err(watch_failed)?;
                }
            }
        }

        manifests.push((
            index as u32,
            listing.manifest(&entry.local).map_err(failed)?,
        ));
        rules.push(listing.rules().clone());
        rule_files.extend(listing.rule_files().iter().cloned());
        listings.push(listing);
    }

    Ok(FullListing {
        listings,
        manifests,
        sources,
        rules,
        rule_files,
    })
}

/// Packs the changes of every entry in `changes` incrementally, with each entry's `rules`.
/// Returns `None` when a change touched the rules, so the trees need a full push. Leaves out the
/// entries without a change.
fn pack_all_changes(
    entries: &[SyncEntry],
    rules: &[IgnoreRules],
    changes: &Changes,
    mut watcher: Option<&mut DirectoryWatcher>,
) -> CliResult<Option<Vec<PackedEntry>>> {
    let mut packed = Vec::new();

    for (&index, changed) in &changes.per_entry {
        let (Some(entry), Some(rules)) = (entries.get(index), rules.get(index)) else {
            continue;
        };

        let packed_entry = pack_changes(
            index as u32,
            &entry.local,
            rules,
            changed,
            &mut |directory| {
                watcher.as_deref_mut().map_or(Ok(()), |watcher| {
                    watcher.watch_directory(directory).map_err(io::Error::other)
                })
            },
        )
        .map_err(|error| read_failed(&entry.local, error))?;

        let Some(packed_entry) = packed_entry else {
            return Ok(None);
        };

        if packed_entry.plan.files + packed_entry.plan.directories > 0
            || packed_entry.deleted.is_empty().not()
        {
            packed.push(packed_entry);
        }
    }

    Ok(Some(packed))
}

/// Whether [`DirectoryWatcher`] watches each entry's tree whole, once.
const WATCH_WHOLE_TREES: bool = cfg!(target_os = "macos");

/// Watches the directories of the pushed trees, which each listing starts watching right before
/// it reads them.
///
/// inotify on Linux watches each directory on its own, so a directory is watched alone, without
/// its subdirectories, and an ignored tree such as `node_modules` takes no watch. A directory that
/// is made again at the same path is a new one, which needs a new watch.
///
/// The FSEvents backend of notify on macOS watches by path. On each new watch, it stops its
/// stream, adds the path and starts a new stream over every path so far, so a change made
/// between two watches is lost, and the paths pile up. So there each entry's directory is watched
/// once, with its subdirectories, before its first listing, and a directory below it, or one that
/// is watched already, takes no new watch.
struct DirectoryWatcher {
    watcher: RecommendedWatcher,

    /// The directories watched so far, with how, when [`WATCH_WHOLE_TREES`] holds.
    watched: Vec<(PathBuf, RecursiveMode)>,
}

impl DirectoryWatcher {
    /// Starts watching the tree under `local` whole, on macOS. Elsewhere, the listing watches each
    /// directory of the tree when it reads it.
    fn watch_tree(&mut self, local: &Path) -> notify::Result<()> {
        if WATCH_WHOLE_TREES {
            self.watch(local, RecursiveMode::Recursive)
        } else {
            Ok(())
        }
    }

    /// Starts watching `directory`, without its subdirectories, unless a watch covers it already.
    fn watch_directory(&mut self, directory: &Path) -> notify::Result<()> {
        self.watch(directory, RecursiveMode::NonRecursive)
    }

    fn watch(&mut self, directory: &Path, mode: RecursiveMode) -> notify::Result<()> {
        let covered = self.watched.iter().any(|(watched, watched_mode)| {
            *watched_mode == RecursiveMode::Recursive && directory.starts_with(watched)
                || watched == directory && mode == RecursiveMode::NonRecursive
        });
        if covered {
            return Ok(());
        }

        match self.watcher.watch(directory, mode) {
            Ok(()) => {
                if WATCH_WHOLE_TREES {
                    self.watched.push((directory.to_owned(), mode));
                }
                Ok(())
            }
            // A directory that is gone by now has its removal on the way as an event, and the
            // directory of a rule file that doesn't exist yet may not exist either.
            Err(error) if matches!(error.kind, notify::ErrorKind::PathNotFound) => Ok(()),
            Err(error) => Err(error),
        }
    }
}

/// The error of an entry whose tree under `path` the CLI couldn't read, or couldn't watch: a
/// listing that watches the directories it reads carries the watcher's error in an `io::Error`.
fn read_failed(path: &Path, error: io::Error) -> CliError {
    match error.downcast::<notify::Error>() {
        Ok(error) => CliError::from(PreviewSyncError::WatchFailed {
            path: path.to_owned(),
            error,
        }),
        Err(error) => CliError::from(PreviewSyncError::ReadFailed {
            path: path.to_owned(),
            error,
        }),
    }
}

/// What the watcher saw change, by entry, since the last push.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Changes {
    /// The changed paths of each entry, by its index, relative to its `local`.
    per_entry: BTreeMap<usize, BTreeSet<PathBuf>>,

    /// Whether only a full push can sync the trees: the watcher lost events, the rules changed,
    /// or an earlier batch failed to pack.
    full: bool,
}

impl Changes {
    fn is_empty(&self) -> bool {
        self.full.not() && self.per_entry.is_empty()
    }

    /// Adds the paths of `batch` to every entry whose `local` holds them, leaving out the paths
    /// that the entry's `rules`, from its last full push, ignore whatever their kind. Local
    /// directories may overlap, and a file under two of them goes into two remotes. A change to
    /// a file in `rule_files`, outside the trees, or to a `.gitignore` that the rules read, in a
    /// directory that they don't ignore, changes the rules.
    fn merge(
        &mut self,
        batch: Batch,
        entries: &[SyncEntry],
        rule_files: &BTreeSet<PathBuf>,
        rules: &[IgnoreRules],
    ) {
        self.full |= batch.lost;

        for path in batch.paths {
            if rule_files.contains(&path) {
                self.full = true;
                continue;
            }

            for (index, entry) in entries.iter().enumerate() {
                let Ok(relative) = path.strip_prefix(&entry.local) else {
                    continue;
                };
                let entry_rules = rules.get(index);

                // A change to a child is the child's event, so an event of the entry's own
                // directory means that the directory was removed or replaced. Only a full push
                // lists the directory that is there now, and watches it.
                if relative.as_os_str().is_empty() {
                    self.full = true;
                    continue;
                }

                // A `.gitignore` in a directory that the rules don't ignore is a source of them,
                // which git reads also when a rule matches the file itself, so it changes the
                // rules whether it was created, changed or deleted. So does a directory that holds
                // a source, or lies above one, when it is replaced or deleted whole.
                if (relative
                    .file_name()
                    .is_some_and(|name| name == ".gitignore")
                    && relative.parent().is_none_or(|parent| {
                        entry_rules.is_none_or(|rules| rules.is_ignored(parent, true).not())
                    }))
                    || entry_rules.is_some_and(|rules| rules.has_source_within(relative))
                {
                    self.full = true;
                    continue;
                }

                if entry_rules.is_some_and(|rules| {
                    rules.is_ignored(relative, false) && rules.is_ignored(relative, true)
                }) {
                    continue;
                }

                self.per_entry
                    .entry(index)
                    .or_default()
                    .insert(relative.to_owned());
            }
        }
    }
}

/// The changes that the watcher saw since the last batch.
#[derive(Debug, Default)]
pub(super) struct Batch {
    /// The files, directories and symlinks that were created, changed, removed or renamed.
    paths: BTreeSet<PathBuf>,

    /// Whether the watcher lost events, so that only a new listing tells what changed.
    lost: bool,
}

/// What the watcher saw since the last batch. The watcher's handler collects it as the events
/// come, so that during a long push, while the CLI reads no events, the batch holds one entry per
/// changed path.
#[derive(Default)]
struct Collected {
    batch: Batch,

    /// Counts the events, so that a batch waits until they stop.
    events: u64,
}

/// Watches the pushed trees through a [`DirectoryWatcher`], and collects their changes into
/// batches.
struct TreeWatcher {
    /// Lent to the listing while it runs on a blocking thread (see [`Self::take`]).
    watcher: Option<DirectoryWatcher>,

    collected: Arc<Mutex<Collected>>,

    /// Notified on each event.
    changed: Arc<Notify>,

    /// When the batch that [`Self::next_batch`] waits for must end, even if events keep coming.
    batch_ends_by: Option<tokio::time::Instant>,
}

impl TreeWatcher {
    fn new() -> CliResult<Self> {
        let collected = Arc::new(Mutex::new(Collected::default()));
        let changed = Arc::new(Notify::new());

        let watcher = notify::recommended_watcher({
            let collected = collected.clone();
            let changed = changed.clone();
            move |event: notify::Result<notify::Event>| {
                // The CLI's own reads of the tree are most of the events, so they don't take the
                // lock.
                if let Ok(event) = &event
                    && event.need_rescan().not()
                    && changes_the_tree(&event.kind).not()
                {
                    return;
                }

                let mut collected = collected.lock().expect("the lock holders don't panic");
                match event {
                    Ok(event) if event.need_rescan() => collected.batch.lost = true,
                    Ok(event) => collected.batch.paths.extend(event.paths),
                    Err(_) => collected.batch.lost = true,
                }
                collected.events += 1;
                drop(collected);
                changed.notify_one();
            }
        })
        .map_err(PreviewSyncError::WatchInitFailed)?;

        Ok(Self {
            watcher: Some(DirectoryWatcher {
                watcher,
                watched: Vec::new(),
            }),
            collected,
            changed,
            batch_ends_by: None,
        })
    }

    fn take(&mut self) -> DirectoryWatcher {
        self.watcher
            .take()
            .expect("the watcher is back before the next listing")
    }

    fn put_back(&mut self, watcher: DirectoryWatcher) {
        self.watcher = Some(watcher);
    }

    fn events(&self) -> u64 {
        self.collected
            .lock()
            .expect("the lock holders don't panic")
            .events
    }

    /// Waits for the next change, then until the files stay unchanged, so that one save of
    /// several files makes one push, and returns what changed.
    ///
    /// Cancel-safe: a call that is dropped before it returns leaves what it waited for to the
    /// next call.
    async fn next_batch(&mut self) -> Batch {
        let ends_by = match self.batch_ends_by {
            Some(ends_by) => ends_by,
            None => {
                while self.events() == 0 {
                    self.changed.notified().await;
                }
                let ends_by = tokio::time::Instant::now() + WATCH_MAX_DELAY;
                self.batch_ends_by = Some(ends_by);
                ends_by
            }
        };

        loop {
            let events = self.events();
            let quiet_by = (tokio::time::Instant::now() + WATCH_DEBOUNCE).min(ends_by);
            tokio::time::sleep_until(quiet_by).await;

            if self.events() == events || tokio::time::Instant::now() >= ends_by {
                break;
            }
        }

        self.batch_ends_by = None;
        let mut collected = self.collected.lock().expect("the lock holders don't panic");
        collected.events = 0;
        std::mem::take(&mut collected.batch)
    }
}

/// `error` with each of its causes, on one line, for a progress message, which shows no causes
/// on its own. A cause that the message already holds, because an error put its source into its
/// own message, isn't repeated.
pub(super) fn with_causes(error: &dyn std::error::Error) -> String {
    let mut message = error.to_string();
    let mut cause = error.source();
    while let Some(error) = cause {
        let text = error.to_string();
        if message.contains(&text).not() {
            message.push_str(": ");
            message.push_str(&text);
        }
        cause = error.source();
    }
    message
}

/// Whether an event of `kind` can change the files under a watched directory. Listing and
/// packing a tree read it, and the watcher reports those reads too, so counting them would make
/// every push start the next one. `Other` includes the watcher's notice that the kernel dropped
/// events, which [`Event::need_rescan`](notify::Event::need_rescan) reports too.
fn changes_the_tree(kind: &EventKind) -> bool {
    match kind {
        EventKind::Create(_) | EventKind::Remove(_) | EventKind::Other => true,
        EventKind::Modify(ModifyKind::Metadata(MetadataKind::AccessTime)) => false,
        EventKind::Modify(_) => true,
        EventKind::Access(_) | EventKind::Any => false,
    }
}

/// The state of `prepare` in the words of `mirrord preview sync` and `mirrord preview status`, or
/// `None` when it didn't run. `error` is the part of its error to show, which starts on a line of
/// its own when it has more than one line.
pub(super) fn describe_prepare(prepare: &PrepareReport, error: Option<&str>) -> Option<String> {
    match (prepare.state, error) {
        (PrepareState::NotRun, _) => None,
        (PrepareState::Failed, Some(error)) if error.contains('\n') => {
            Some(format!("prepare: failed:\n{error}"))
        }
        (PrepareState::Failed, Some(error)) => Some(format!("prepare: failed: {error}")),
        (state, _) => Some(format!("prepare: {state}")),
    }
}

/// The app's state in the words of `mirrord preview sync` and `mirrord preview status`.
pub(super) fn describe_app(app: &AppReport) -> String {
    let state = app.state;
    match (app.restarts, app.last_exit_code) {
        (0, _) => state.to_string(),
        (restarts, Some(code)) => {
            format!("{state}, restarted {restarts} times, last exit code {code}")
        }
        (restarts, None) => format!("{state}, restarted {restarts} times"),
    }
}
