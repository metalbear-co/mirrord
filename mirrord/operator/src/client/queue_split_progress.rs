//! Reports what a starting session's queue split is waiting on.

use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    ops::Not,
    time::Duration,
};

use http::StatusCode;
use kube::{Api, Client, api::ListParams};
use mirrord_config::feature::split_queues::{QueueKind, QueueMode, SplitQueuesConfig};
use mirrord_progress::Progress;
use tokio::time::Instant;

use crate::{
    client::KEEP_ALIVE_INTERVAL,
    crd::queue_split::{QueueSplit, QueueSplitHeldQueue, QueueSplitQueue, QueueSplitSpec},
};

const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// How long a split may wait before mirrord warns about it.
const WARN_AFTER: Duration = Duration::from_secs(30);

/// `QueueSplitQueue::queue_type` of a Temporal task queue, as the operator labels it.
const TEMPORAL_QUEUE_TYPE: &str = "Temporal";

/// Shows what the queue split owned by one session waits on as a progress task.
///
/// Reads the operator's queue split view, so an operator without it, or a user not allowed to
/// read it, gets no report. Dropping it without [`QueueSplitProgress::finish`] fails the open
/// task.
pub(crate) struct QueueSplitProgress<'a, P: Progress> {
    api: Api<QueueSplit>,
    session: String,
    progress: &'a P,
    task: Option<P>,
    message: Option<String>,
    waiting_since: Option<Instant>,
    warned: bool,
    warnings: SplitWarnings,
    /// Temporal task queues already warned about, so each is named once.
    warned_temporal: BTreeSet<String>,
    /// Held queues already warned about, so a hold that lasts across polls is named once.
    warned_held: BTreeSet<HeldQueueKey>,
    /// Queues without a filter already warned about, by queue id and broker type, so a queue
    /// that every cluster of a multi-cluster session reports is named once. The list form of
    /// `split_queues` can give one id to two brokers, and each is a queue of its own.
    warned_no_filter: BTreeSet<(String, String)>,
    available: bool,
}

/// What tells two holds apart: the queue id from the user's config and the task kind it holds.
/// Two ids can name the same task queue in different Temporal namespaces, so the queue name is
/// not enough; the virtual queue a hold waits on can move while the hold lasts, so it is not
/// part of the key.
type HeldQueueKey = (String, String);

/// Whether this stage prints the warnings about the split's queues: the Temporal mirror
/// warning, the held queue warning and the warning about a queue without a filter. Each must
/// reach the user once per session start, and a fresh copy's split is reported twice, by the
/// copy wait and by the connect that follows, so one stage defers.
pub(crate) enum SplitWarnings {
    /// Left to the connect that follows, which sees the same split.
    Deferred,
    /// Printed by this stage.
    Printed {
        /// Ids of the Temporal task queues the user asked to mirror, see [`mirror_requested`].
        mirror_requested: BTreeSet<String>,
        /// The config names a Temporal queue, so a mirror request or a hold can exist. Holds
        /// are Temporal only, so without one there is no Temporal warning to miss.
        temporal_configured: bool,
        /// The config has an entry without a filter of its own, so a queue without any filter
        /// can exist. Only such an entry can leave a queue without one.
        entry_without_filter: bool,
    },
}

impl SplitWarnings {
    /// Prints the warnings `config` can produce.
    pub(crate) fn printed(config: &SplitQueuesConfig) -> Self {
        Self::Printed {
            mirror_requested: mirror_requested(config),
            temporal_configured: config.of_kind(QueueKind::Temporal).next().is_some(),
            entry_without_filter: config.uses_split_config_filters(),
        }
    }

    /// Whether a Temporal warning can be due in this stage.
    fn may_warn_temporal(&self) -> bool {
        matches!(
            self,
            Self::Printed {
                temporal_configured: true,
                ..
            }
        )
    }

    /// Whether a warning about a queue without a filter can be due in this stage.
    fn may_warn_no_filter(&self) -> bool {
        matches!(
            self,
            Self::Printed {
                entry_without_filter: true,
                ..
            }
        )
    }

    /// Whether any warning can be due in this stage.
    fn may_warn(&self) -> bool {
        self.may_warn_temporal() || self.may_warn_no_filter()
    }
}

impl<'a, P: Progress> QueueSplitProgress<'a, P> {
    pub(crate) fn new(
        client: Client,
        namespace: &str,
        session: String,
        warnings: SplitWarnings,
        progress: &'a P,
    ) -> Self {
        Self {
            api: Api::namespaced(client, namespace),
            session,
            progress,
            task: None,
            message: None,
            waiting_since: None,
            warned: false,
            warnings,
            warned_temporal: BTreeSet::new(),
            warned_held: BTreeSet::new(),
            warned_no_filter: BTreeSet::new(),
            available: true,
        }
    }

    /// The task that shows what the split waits on, while it waits on anything.
    pub(crate) fn waiting_task(&self) -> Option<&P> {
        self.task.as_ref()
    }

    /// Runs `future` while reporting the split, and keeping the IDEs from giving up on it (see
    /// [`Progress::keep_alive`]).
    pub(crate) async fn run<T, E>(
        mut self,
        future: impl Future<Output = Result<T, E>>,
    ) -> Result<T, E> {
        let output = {
            let report = async {
                let mut last_keep_alive = Instant::now();
                loop {
                    tokio::time::sleep(POLL_INTERVAL).await;
                    self.poll().await;
                    if last_keep_alive.elapsed() >= KEEP_ALIVE_INTERVAL {
                        self.waiting_task().unwrap_or(self.progress).keep_alive();
                        last_keep_alive = Instant::now();
                    }
                }
            };

            tokio::select! {
                output = future => output,
                _ = report => unreachable!("reporting never ends"),
            }
        };

        if output.is_ok() {
            self.finish().await;
        }

        output
    }

    /// Reads the split once and reports any change in what it waits on.
    pub(crate) async fn poll(&mut self) {
        if !self.available {
            return;
        }

        let splits = match tokio::time::timeout(
            POLL_INTERVAL,
            self.api.list(&ListParams::default()),
        )
        .await
        {
            Ok(Ok(splits)) => splits.items,
            Ok(Err(kube::Error::Api(status)))
                if matches!(
                    StatusCode::from_u16(status.code),
                    Ok(StatusCode::FORBIDDEN | StatusCode::NOT_FOUND)
                ) =>
            {
                tracing::debug!(
                    ?status,
                    "Queue split view unavailable, not reporting the split"
                );
                self.available = false;

                return;
            }
            Ok(Err(error)) => {
                tracing::debug!(%error, "Failed to read the queue split view");

                return;
            }
            Err(_elapsed) => {
                tracing::debug!("Timed out reading the queue split view");

                return;
            }
        };

        // Every split of the namespace stays in reach: a hold on this session's split can wait
        // on another session's queue, which only that session's split names.
        let own = splits
            .iter()
            .filter(|split| split.spec.session.eq_ignore_ascii_case(&self.session))
            .collect::<Vec<_>>();
        self.warn_temporal_mirror(&own);
        self.warn_held_queues(&splits, &own);
        self.warn_no_filter_queues(&own);

        let message = match SplitWait::of(own) {
            SplitWait::Pods(message) => message,
            SplitWait::Done => {
                if let Some(mut task) = self.task.take() {
                    task.success(None);
                }
                self.message = None;
                self.waiting_since = None;

                return;
            }
            SplitWait::Unknown => return,
        };

        if self.message.as_ref() != Some(&message) {
            if let Some(mut task) = self.task.take() {
                task.success(None);
            }

            self.task = Some(self.progress.subtask(&message));
        }

        let waiting_since = *self.waiting_since.get_or_insert_with(Instant::now);
        if !self.warned && waiting_since.elapsed() >= WARN_AFTER {
            self.progress
                .warning(&format!("queue splitting is {message}"));
            self.warned = true;
        }

        self.message = Some(message);
    }

    /// Warns once per Temporal task queue the user asked to mirror. Temporal supports `steal`
    /// only, so the operator runs the queue as `steal` and the local worker takes tasks away from
    /// the deployed one; the user should hear that before the first task arrives.
    fn warn_temporal_mirror(&mut self, own: &[&QueueSplit]) {
        let SplitWarnings::Printed {
            mirror_requested, ..
        } = &self.warnings
        else {
            return;
        };
        let queues = own
            .iter()
            .filter_map(|split| split.status.as_ref())
            .flat_map(|status| &status.queues);
        for id in temporal_mirror_requests(mirror_requested, queues) {
            if self.warned_temporal.insert(id.to_owned()) {
                self.progress.warning(&temporal_mirror_warning(id));
            }
        }
    }

    /// Warns once per held task queue and task kind on this session's `own` splits. The hold
    /// stops tasks for this session too, and the operator log is the only other place that says
    /// so. `listed` are all the splits the view returned, which name the queue the hold waits
    /// on. Like every report here this runs only while the session starts; a hold that begins
    /// later shows in `mirrord queues status` on demand.
    fn warn_held_queues(&mut self, listed: &[QueueSplit], own: &[&QueueSplit]) {
        if !self.warnings.may_warn_temporal() {
            return;
        }
        for (key, warning) in held_queue_warnings(listed, own) {
            if self.warned_held.insert(key) {
                self.progress.warning(&warning);
            }
        }
    }

    /// Warns once per queue of this session's `own` splits that has no filter. Nothing tells the
    /// user otherwise that the local process will never get a message from it.
    fn warn_no_filter_queues(&mut self, own: &[&QueueSplit]) {
        if !self.warnings.may_warn_no_filter() {
            return;
        }
        let queues = own
            .iter()
            .filter_map(|split| split.status.as_ref())
            .flat_map(|status| &status.no_filter_queues);
        for queue in queues {
            if self
                .warned_no_filter
                .insert((queue.id.clone(), queue.queue_type.clone()))
            {
                self.progress
                    .warning(&no_filter_queue_warning(&queue.id, &queue.queue_type));
            }
        }
    }

    /// Completes the open task, if any, after one last read of the split, so a warning that is
    /// due is printed before the local process starts receiving queue messages.
    ///
    /// The caller finishes once the session is ready, which can happen before the first poll: a
    /// session joining a split that already runs is ready almost at once. Without this read it
    /// would miss the Temporal mirror warning, a held queue that was there from the start and a
    /// queue without a filter. A stage that defers the warnings, or a config that can produce
    /// none of them (no Temporal queue and no entry without a filter), has nothing to gain from
    /// the read and skips it rather than spend up to [`POLL_INTERVAL`] more on a slow API server.
    pub(crate) async fn finish(mut self) {
        if self.warnings.may_warn() {
            self.poll().await;
        }
        if let Some(mut task) = self.task.take() {
            task.success(None);
        }
    }
}

/// Warnings due for the held queues of the session's `own` splits, keyed so the caller prints
/// each hold once. A multi-cluster session has one split per cluster, each holding its own
/// buffers; when two clusters hold the same queue for the same task kind, the key folds them
/// into one warning, which names every full queue and whose it is, since the clusters can
/// wait on different workers.
fn held_queue_warnings(
    listed: &[QueueSplit],
    own: &[&QueueSplit],
) -> BTreeMap<HeldQueueKey, String> {
    let mut waits = BTreeMap::<HeldQueueKey, Vec<(&QueueSplitHeldQueue, String)>>::new();
    for split in own {
        for held in split.status.iter().flat_map(|status| &status.held_queues) {
            let owner = full_queue_owner(held, &split.spec, listed);
            waits
                .entry((held.id.clone(), held.task_kind.clone()))
                .or_default()
                .push((held, owner));
        }
    }

    waits
        .into_iter()
        .filter_map(|(key, waits)| Some((key, held_queue_warning(&waits)?)))
        .collect()
}

/// Warning printed when the operator has paused a task queue, from every report of that hold:
/// the earliest start time, then the full queues after `full:`, grouped by whose they are (see
/// [`full_queue_owner`]). An operator that does not say when the hold started leaves the time
/// out. `None` when there is no report.
fn held_queue_warning(waits: &[(&QueueSplitHeldQueue, String)]) -> Option<String> {
    let (held, _) = waits.first()?;
    let since = waits
        .iter()
        .filter_map(|(held, _)| held.since.as_ref())
        .min_by_key(|since| since.0)
        .map(|since| format!(" since {}", since.0))
        .unwrap_or_default();

    let mut by_owner = BTreeMap::<&str, BTreeSet<&str>>::new();
    for (held, owner) in waits {
        by_owner
            .entry(owner.as_str())
            .or_default()
            .insert(held.full_queue.as_str());
    }
    let full = by_owner
        .iter()
        .map(|(owner, queues)| {
            let queues = queues
                .iter()
                .map(|queue| format!("`{queue}`"))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{owner} ({queues})")
        })
        .collect::<Vec<_>>()
        .join(", ");

    Some(format!(
        "Temporal task queue `{queue}` is paused for {kind} tasks{since}, so no worker on it \
         gets new {kind} tasks; full: {full}",
        queue = held.queue,
        kind = held.task_kind,
    ))
}

/// Describes who reads the virtual queue `held` waits on, so the user knows whose worker has to
/// take tasks: the deployed workload, their own session, or another session. The queue is one
/// of the `tmpQueues` of a split on the same target as `holder`, the split that reports the
/// hold, and its `scope` and the split's session say whose it is. Splits on other targets are
/// skipped, since a custom name template can give their queues the same name. The first split
/// on the target that names the queue wins: the default Temporal template puts `RANDOM` in
/// every name, but a custom one does not have to, so two sessions on one target can share a
/// session queue name and the warning can then name the wrong session. A queue no listed split
/// names (its session ended between the two reads) is described by name.
fn full_queue_owner(
    held: &QueueSplitHeldQueue,
    holder: &QueueSplitSpec,
    listed: &[QueueSplit],
) -> String {
    let owner = listed.iter().find_map(|split| {
        if split.spec.target != holder.target {
            return None;
        }
        let tmp = split
            .status
            .as_ref()?
            .tmp_queues
            .iter()
            .find(|tmp| tmp.name == held.full_queue)?;
        Some((split, tmp.scope.as_str()))
    });

    match owner {
        Some((_, "workload")) => "the queue the deployed workload reads from".to_owned(),
        Some((split, _)) if split.spec.session.eq_ignore_ascii_case(&holder.session) => {
            "your own session's queue".to_owned()
        }
        Some((split, _)) => format!(
            "the queue of session {} of {}",
            split.spec.session, split.spec.owner.username
        ),
        None => "a virtual task queue".to_owned(),
    }
}

/// Warning printed when a Temporal queue the user asked to mirror runs as `steal`.
pub fn temporal_mirror_warning(id: &str) -> String {
    format!(
        "queue `{id}` is a Temporal task queue, and Temporal supports steal only: \
         matching tasks are stolen from the deployed worker instead of mirrored"
    )
}

/// Warning printed when a queue of the session has no filter: neither its `split_queues` entry
/// nor the split config's queue entry selects any message for the session. `queue_type` is the
/// broker type as the operator labels it, the label `mirrord queues status` shows (such as
/// `GooglePubSub`), which can differ from the config's `queue_type` (`GCPPubSub`).
fn no_filter_queue_warning(id: &str, queue_type: &str) -> String {
    format!("queue `{id}` ({queue_type}) has no filter and will receive nothing")
}

/// Ids of the Temporal task queues `config` asks to mirror. `mirrord up` in mirror mode sends one
/// `*` entry per broker, and the Temporal one covers every Temporal queue the operator resolves.
/// A `*` entry for another broker says nothing about Temporal queues, so it does not count.
fn mirror_requested(config: &SplitQueuesConfig) -> BTreeSet<String> {
    config
        .of_kind(QueueKind::Temporal)
        .filter(|split| split.queue_mode == QueueMode::Mirror)
        .map(|split| split.queue_id.to_owned())
        .collect()
}

/// Ids of the Temporal task queues in `queues` that `mirror_requested` covers, by exact id or
/// through `*`. These run as `steal`, the only mode Temporal supports.
fn temporal_mirror_requests<'a>(
    mirror_requested: &BTreeSet<String>,
    queues: impl IntoIterator<Item = &'a QueueSplitQueue>,
) -> BTreeSet<&'a str> {
    let all = mirror_requested.contains("*");
    queues
        .into_iter()
        .filter(|queue| queue.queue_type == TEMPORAL_QUEUE_TYPE)
        .filter(|queue| all || mirror_requested.contains(&queue.id))
        .map(|queue| queue.id.as_str())
        .collect()
}

/// What the splits of one session wait on.
#[derive(Debug, PartialEq, Eq)]
enum SplitWait {
    /// Target pods that are not ready, described.
    Pods(String),
    /// Nothing: the splits are not waiting on target pods.
    Done,
    /// No split yet, or one failed.
    Unknown,
}

impl SplitWait {
    /// Reads what `splits` wait on. A multi-cluster session has one split per workload cluster.
    fn of<'a>(splits: impl IntoIterator<Item = &'a QueueSplit>) -> Self {
        let statuses = splits
            .into_iter()
            .filter_map(|split| split.status.as_ref())
            .collect::<Vec<_>>();
        if statuses.is_empty() || statuses.iter().any(|status| status.phase == "Failed") {
            return Self::Unknown;
        }

        let pods = statuses
            .iter()
            .filter(|status| status.phase == "Pending")
            .flat_map(|status| &status.target_pods)
            .filter(|pod| pod.ready.not())
            .map(|pod| {
                let reason = pod.reason.as_deref().unwrap_or("not ready");

                format!("pod `{}`: {reason}", pod.name)
            })
            .collect::<Vec<_>>();
        if pods.is_empty() {
            return Self::Done;
        }

        Self::Pods(format!(
            "waiting for a target pod to restart with the split queues and become ready: {}",
            pods.join("; ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use k8s_openapi::{apimachinery::pkg::apis::meta::v1::Time, jiff::Timestamp};
    use mirrord_config::{
        env_key::EnvKey,
        feature::split_queues::{
            QueueKind, QueueMode, QueueSplit as QueueSplitConfig, SplitQueuesConfig,
        },
    };

    use super::{
        HeldQueueKey, SplitWait, SplitWarnings, held_queue_warnings, mirror_requested,
        temporal_mirror_requests,
    };
    use crate::crd::{
        queue_split::{
            QueueSplit, QueueSplitHeldQueue, QueueSplitQueue, QueueSplitSpec, QueueSplitStatus,
            QueueSplitTargetPod, QueueSplitTmpQueue,
        },
        session::{KubeResourceTarget, SessionOwner, SessionTarget},
    };

    fn split_of(session: &str, username: &str, status: QueueSplitStatus) -> QueueSplit {
        split_on("consumer", session, username, status)
    }

    fn split_on(
        workload: &str,
        session: &str,
        username: &str,
        status: QueueSplitStatus,
    ) -> QueueSplit {
        let mut split = QueueSplit::new(
            &format!("{}.{workload}.deployment", session.to_lowercase()),
            QueueSplitSpec {
                session: session.to_owned(),
                target: SessionTarget::KubeResource(KubeResourceTarget {
                    api_version: "apps/v1".to_owned(),
                    kind: "Deployment".to_owned(),
                    name: workload.to_owned(),
                    container: "app".to_owned(),
                }),
                owner: SessionOwner {
                    user_id: username.to_owned(),
                    username: username.to_owned(),
                    hostname: "host".to_owned(),
                    k8s_username: username.to_owned(),
                },
                filters: Vec::new(),
            },
        );
        split.status = Some(status);
        split
    }

    fn split(phase: &str, target_pods: Vec<QueueSplitTargetPod>) -> QueueSplit {
        split_of(
            "A1B2",
            "user",
            QueueSplitStatus {
                phase: phase.to_owned(),
                target_pods,
                ..Default::default()
            },
        )
    }

    fn pod(name: &str, ready: bool, reason: Option<&str>) -> QueueSplitTargetPod {
        QueueSplitTargetPod {
            name: name.to_owned(),
            patched: true,
            ready,
            reason: reason.map(ToOwned::to_owned),
        }
    }

    #[test]
    fn pending_split_lists_the_pods_that_are_not_ready() {
        let split = split(
            "Pending",
            vec![
                pod("a", false, Some("container `app` is running but not ready")),
                pod("b", true, None),
                pod("c", false, None),
            ],
        );

        assert_eq!(
            SplitWait::of([&split]),
            SplitWait::Pods(
                "waiting for a target pod to restart with the split queues and become ready: \
                 pod `a`: container `app` is running but not ready; pod `c`: not ready"
                    .to_owned()
            )
        );
    }

    #[test]
    fn splits_on_several_clusters_list_every_pending_pod() {
        let east = split("Pending", vec![pod("a", false, Some("starting"))]);
        let west = split("Pending", vec![pod("b", false, Some("unschedulable"))]);
        let done = split("Ready", vec![pod("c", true, None)]);

        assert_eq!(
            SplitWait::of([&east, &west, &done]),
            SplitWait::Pods(
                "waiting for a target pod to restart with the split queues and become ready: \
                 pod `a`: starting; pod `b`: unschedulable"
                    .to_owned()
            )
        );
    }

    #[test]
    fn split_without_pending_pods_waits_on_nothing() {
        assert_eq!(
            SplitWait::of([&split("Pending", Vec::new())]),
            SplitWait::Done
        );
        assert_eq!(
            SplitWait::of([&split("Ready", vec![pod("a", false, Some("starting"))])]),
            SplitWait::Done
        );
    }

    #[test]
    fn missing_or_failed_split_is_unknown() {
        assert_eq!(SplitWait::of([]), SplitWait::Unknown);
        assert_eq!(
            SplitWait::of([
                &split("Pending", vec![pod("a", false, Some("starting"))]),
                &split("Failed", Vec::new()),
            ]),
            SplitWait::Unknown
        );
    }

    fn resolved(id: &str, queue_type: &str) -> QueueSplitQueue {
        QueueSplitQueue {
            id: id.to_owned(),
            queue_type: queue_type.to_owned(),
            ..Default::default()
        }
    }

    fn ids<const N: usize>(ids: [&str; N]) -> BTreeSet<String> {
        ids.into_iter().map(ToOwned::to_owned).collect()
    }

    /// Only Temporal queues whose mode is `mirror` need a warning: the default `steal` is what
    /// Temporal runs anyway, and a `*` mirror entry for another broker says nothing about
    /// Temporal queues, so neither shows up in the requested set.
    #[test]
    fn mirror_requested_skips_steal_queues() {
        let config = SplitQueuesConfig::from_splits([
            QueueSplitConfig {
                queue_mode: QueueMode::Mirror,
                ..QueueSplitConfig::new("tasks", QueueKind::Temporal)
            },
            QueueSplitConfig::new("orders", QueueKind::Kafka),
            QueueSplitConfig {
                queue_mode: QueueMode::Mirror,
                ..QueueSplitConfig::new("*", QueueKind::Kafka)
            },
        ]);
        assert_eq!(mirror_requested(&config), ids(["tasks"]));

        let key = EnvKey::Provided("session".to_owned());
        let up = SplitQueuesConfig::all_wildcard_with_mode(&key, QueueMode::Mirror);
        assert_eq!(mirror_requested(&up), ids(["*"]));

        let up_steal = SplitQueuesConfig::all_wildcard_with_mode(&key, QueueMode::Steal);
        assert_eq!(mirror_requested(&up_steal), BTreeSet::new());
    }

    /// The last read at the end of session start, and the warnings it is for, are due only in
    /// the stage that prints them and only when the config can produce one: a Kafka only
    /// session whose entries all set a filter has no hold, no mirror warning and no queue
    /// without a filter to miss, and `mirrord up` names every broker.
    #[test]
    fn split_warnings_are_due_only_with_a_temporal_queue_or_an_entry_without_a_filter() {
        assert!(!SplitWarnings::Deferred.may_warn());

        let kafka_filtered = QueueSplitConfig {
            jq_filter: Some("true".to_owned()),
            ..QueueSplitConfig::new("orders", QueueKind::Kafka)
        };
        let kafka_only = SplitQueuesConfig::from_splits([kafka_filtered.clone()]);
        assert!(!SplitWarnings::printed(&kafka_only).may_warn());

        let kafka_without_filter =
            SplitQueuesConfig::from_splits([QueueSplitConfig::new("orders", QueueKind::Kafka)]);
        let warnings = SplitWarnings::printed(&kafka_without_filter);
        assert!(warnings.may_warn());
        assert!(!warnings.may_warn_temporal());

        let with_temporal = SplitQueuesConfig::from_splits([
            kafka_filtered,
            QueueSplitConfig {
                jq_filter: Some("true".to_owned()),
                ..QueueSplitConfig::new("tasks", QueueKind::Temporal)
            },
        ]);
        let warnings = SplitWarnings::printed(&with_temporal);
        assert!(warnings.may_warn());
        assert!(!warnings.may_warn_no_filter());

        let key = EnvKey::Provided("session".to_owned());
        let up = SplitQueuesConfig::all_wildcard_with_mode(&key, QueueMode::Steal);
        assert!(SplitWarnings::printed(&up).may_warn());
    }

    /// A Temporal queue the user named with `queue_mode: mirror` is reported; a Temporal queue
    /// left at `steal` and a non-Temporal queue asked to mirror are not.
    #[test]
    fn temporal_queue_requested_by_id_is_reported() {
        let queues = [
            resolved("tasks", "Temporal"),
            resolved("other-tasks", "Temporal"),
            resolved("orders", "Kafka"),
        ];
        assert_eq!(
            temporal_mirror_requests(&ids(["tasks", "orders"]), &queues),
            BTreeSet::from(["tasks"])
        );
    }

    /// `mirrord up` in mirror mode does not know the queue ids and sends `*`, so every Temporal
    /// queue the operator resolved is reported, each by its real id.
    #[test]
    fn wildcard_mirror_request_reports_every_temporal_queue() {
        let queues = [
            resolved("tasks", "Temporal"),
            resolved("other-tasks", "Temporal"),
            resolved("orders", "Kafka"),
        ];
        assert_eq!(
            temporal_mirror_requests(&ids(["*"]), &queues),
            BTreeSet::from(["other-tasks", "tasks"])
        );
    }

    /// A multi-cluster session has one split per cluster, each listing the same queue; the
    /// warning names the queue once.
    #[test]
    fn same_queue_on_several_splits_is_reported_once() {
        let queues = [resolved("tasks", "Temporal"), resolved("tasks", "Temporal")];
        assert_eq!(
            temporal_mirror_requests(&ids(["*"]), &queues),
            BTreeSet::from(["tasks"])
        );
        assert_eq!(
            temporal_mirror_requests(&BTreeSet::new(), &queues),
            BTreeSet::new()
        );
    }

    fn tmp_queue(scope: &str, name: &str) -> QueueSplitTmpQueue {
        QueueSplitTmpQueue {
            id: "orders".to_owned(),
            queue_type: "Temporal".to_owned(),
            kind: "taskQueue".to_owned(),
            scope: scope.to_owned(),
            original: "order-checkout".to_owned(),
            name: name.to_owned(),
        }
    }

    fn held(task_kind: &str, full_queue: &str) -> QueueSplitHeldQueue {
        QueueSplitHeldQueue {
            id: "orders".to_owned(),
            queue_type: "Temporal".to_owned(),
            queue: "order-checkout".to_owned(),
            task_kind: task_kind.to_owned(),
            full_queue: full_queue.to_owned(),
            since: Some(Time(
                Timestamp::from_second(1_795_860_902).expect("valid timestamp"),
            )),
        }
    }

    fn warning<'a>(warnings: &'a BTreeMap<HeldQueueKey, String>, task_kind: &str) -> &'a str {
        warnings
            .get(&("orders".to_owned(), task_kind.to_owned()))
            .expect("the hold is warned about")
    }

    /// A hold is one warning per queue id and task kind, and the warning says whose queue is
    /// full: the deployed workload's, resolved from the workload-scoped `tmpQueues`, or another
    /// session's, resolved from that session's own split, which only the full listing holds.
    #[test]
    fn held_queue_is_warned_once_naming_whose_queue_is_full() {
        let mine = split_of(
            "A1B2",
            "me",
            QueueSplitStatus {
                phase: "Ready".to_owned(),
                tmp_queues: vec![
                    tmp_queue("workload", "mirrord-tmp-a-main-order-checkout"),
                    tmp_queue("session", "mirrord-tmp-a1b2-order-checkout"),
                ],
                held_queues: vec![
                    held("workflow", "mirrord-tmp-a-main-order-checkout"),
                    held("activity", "mirrord-tmp-c3d4-order-checkout"),
                ],
                ..Default::default()
            },
        );
        let theirs = split_of(
            "C3D4",
            "colleague",
            QueueSplitStatus {
                phase: "Ready".to_owned(),
                tmp_queues: vec![tmp_queue("session", "mirrord-tmp-c3d4-order-checkout")],
                held_queues: vec![held("workflow", "mirrord-tmp-a-main-order-checkout")],
                ..Default::default()
            },
        );
        let listed = vec![mine.clone(), theirs];

        let warnings = held_queue_warnings(&listed, &[&mine]);
        let keys = warnings.keys().cloned().collect::<Vec<_>>();
        assert_eq!(
            keys,
            [
                ("orders".to_owned(), "activity".to_owned()),
                ("orders".to_owned(), "workflow".to_owned()),
            ]
        );

        let workflow = warning(&warnings, "workflow");
        assert_eq!(
            workflow,
            "Temporal task queue `order-checkout` is paused for workflow tasks since \
             2026-11-28T10:15:02Z, so no worker on it gets new workflow tasks; full: the queue \
             the deployed workload reads from (`mirrord-tmp-a-main-order-checkout`)"
        );
        let activity = warning(&warnings, "activity");
        assert!(
            activity.contains("the queue of session C3D4 of colleague"),
            "{activity}"
        );
    }

    /// A multi-cluster session has one split per workload cluster, and each cluster holds the
    /// task queue on its own buffer, so the splits report the same hold with different full
    /// queues, which can belong to different workers. The key folds them into one warning that
    /// names every full queue and whose it is, with the earliest start time, and a hold the
    /// operator reports without a start time does not drop the time the other cluster gave.
    #[test]
    fn holds_from_two_clusters_fold_into_one_warning() {
        let east = split_of(
            "A1B2",
            "me",
            QueueSplitStatus {
                phase: "Ready".to_owned(),
                tmp_queues: vec![tmp_queue("workload", "mirrord-tmp-east-order-checkout")],
                held_queues: vec![held("workflow", "mirrord-tmp-east-order-checkout")],
                ..Default::default()
            },
        );
        let west = split_of(
            "A1B2",
            "me",
            QueueSplitStatus {
                phase: "Ready".to_owned(),
                tmp_queues: vec![tmp_queue("workload", "mirrord-tmp-west-order-checkout")],
                held_queues: vec![
                    QueueSplitHeldQueue {
                        since: None,
                        ..held("workflow", "mirrord-tmp-west-order-checkout")
                    },
                    held("activity", "mirrord-tmp-c3d4-order-checkout"),
                ],
                ..Default::default()
            },
        );
        let north = split_of(
            "A1B2",
            "me",
            QueueSplitStatus {
                phase: "Ready".to_owned(),
                held_queues: vec![held("activity", "mirrord-tmp-north-order-checkout")],
                ..Default::default()
            },
        );
        let theirs = split_of(
            "C3D4",
            "colleague",
            QueueSplitStatus {
                phase: "Ready".to_owned(),
                tmp_queues: vec![tmp_queue("session", "mirrord-tmp-c3d4-order-checkout")],
                ..Default::default()
            },
        );
        let listed = vec![east.clone(), west.clone(), north.clone(), theirs];

        let warnings = held_queue_warnings(&listed, &[&east, &west, &north]);
        assert_eq!(warnings.len(), 2);
        assert_eq!(
            warning(&warnings, "workflow"),
            "Temporal task queue `order-checkout` is paused for workflow tasks since \
             2026-11-28T10:15:02Z, so no worker on it gets new workflow tasks; full: the queue \
             the deployed workload reads from (`mirrord-tmp-east-order-checkout`, \
             `mirrord-tmp-west-order-checkout`)"
        );
        assert_eq!(
            warning(&warnings, "activity"),
            "Temporal task queue `order-checkout` is paused for activity tasks since \
             2026-11-28T10:15:02Z, so no worker on it gets new activity tasks; full: a virtual \
             task queue (`mirrord-tmp-north-order-checkout`), the queue of session C3D4 of \
             colleague (`mirrord-tmp-c3d4-order-checkout`)"
        );
    }

    /// A hold on the session's own queue says so, and a queue no listed split names any more is
    /// described by name rather than dropped. A split on another workload whose custom name
    /// template produced the same queue name does not pass for the owner.
    #[test]
    fn held_queue_owner_falls_back_to_the_queue_name() {
        let mine = split_of(
            "A1B2",
            "me",
            QueueSplitStatus {
                phase: "Ready".to_owned(),
                tmp_queues: vec![tmp_queue("session", "mirrord-tmp-a1b2-order-checkout")],
                held_queues: vec![
                    held("workflow", "mirrord-tmp-a1b2-order-checkout"),
                    held("activity", "mirrord-tmp-gone-order-checkout"),
                ],
                ..Default::default()
            },
        );
        let other_workload = split_on(
            "billing",
            "E5F6",
            "colleague",
            QueueSplitStatus {
                phase: "Ready".to_owned(),
                tmp_queues: vec![tmp_queue("workload", "mirrord-tmp-gone-order-checkout")],
                ..Default::default()
            },
        );
        let listed = vec![mine.clone(), other_workload];

        let warnings = held_queue_warnings(&listed, &[&mine]);
        let workflow = warning(&warnings, "workflow");
        assert!(workflow.contains("your own session's queue"), "{workflow}");
        let activity = warning(&warnings, "activity");
        assert!(
            activity.contains("a virtual task queue (`mirrord-tmp-gone-order-checkout`)"),
            "{activity}"
        );
    }
}
