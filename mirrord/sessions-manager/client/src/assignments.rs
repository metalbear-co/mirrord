use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use mirrord_sessions_manager_protocol::{
    AdmissionVerdict, AgentIdentity, AgentSubscriptionOptions, AssignmentId,
    AssignmentSubscription, ConnectionAssignment, GateState, ServiceScope, SubscriptionOptions,
};

use crate::{
    control_plane::{
        ControlPlaneEvent, ControlPlaneEventStream,
        subscriber::{ControlPlaneSubscriber, ControlPlaneSubscription},
    },
    error::SessionsManagerClientError,
    retry::RetryBudget,
    transport::SessionsManagerTransport,
};

/// Reads an event the way every assignments subscription does.
fn assignment(
    event: ControlPlaneEvent,
) -> Result<Option<ConnectionAssignment>, SessionsManagerClientError> {
    match event {
        ControlPlaneEvent::Assignment(assignment) => Ok(Some(assignment)),
        ControlPlaneEvent::Superseded => Err(SessionsManagerClientError::Superseded),
        // A replica the user named may get an agent later, for example when its job still waits
        // in a queue, so the subscription registers again when the stream ends. Each
        // registration gets `gone` only after the sessions-manager's grace period (30 s in the
        // operator), which paces the registrations. See `IntproxyAssignments::ends_when_gone` for
        // the registrations that `gone` ends.
        ControlPlaneEvent::Gone
        | ControlPlaneEvent::Matched(_)
        | ControlPlaneEvent::Ended(_)
        | ControlPlaneEvent::Admission(_) => Ok(None),
    }
}

/// The [`AgentSubscriptionOptions`] an agent sends on its assignments subscription.
///
/// Read on every subscribe, reconnects included, instead of being encoded once, so that each
/// subscription sends the options as they are when it opens. Clones share one value.
#[derive(Clone, Debug)]
pub(crate) struct SharedAgentOptions(Arc<Mutex<AgentSubscriptionOptions>>);

impl SharedAgentOptions {
    pub(crate) fn new(options: AgentSubscriptionOptions) -> Self {
        Self(Arc::new(Mutex::new(options)))
    }

    /// Sets the gate state that every later subscription sends. A subscription already open keeps
    /// the registration it made.
    pub(crate) fn set_gate(&self, gate: Option<GateState>) {
        self.lock().gate = gate;
    }

    fn lock(&self) -> MutexGuard<'_, AgentSubscriptionOptions> {
        // The options are plain data, replaced whole or field by field, so a panic while they
        // were locked can't leave them in a state worse than any other.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The value of
    /// [`SUBSCRIPTION_OPTIONS_HEADER`](mirrord_sessions_manager_protocol::SUBSCRIPTION_OPTIONS_HEADER).
    /// [`None`] when the options say nothing, so that such an agent subscribes exactly as agents
    /// that predate the header do.
    fn header(&self) -> Option<String> {
        let options = self.lock();
        (*options != AgentSubscriptionOptions::default()).then(|| options.encode())
    }
}

/// What an agent's assignments subscription yields: its assignments, and the verdict on its
/// task's admission gate, which only an agent registered with [`GateState::Pending`] receives.
#[derive(Debug)]
pub(crate) enum AgentEvent {
    Assignment(ConnectionAssignment),
    Admission(AdmissionVerdict),
}

/// An agent's assignments subscription, which sends the agent's current options on every
/// attempt, reconnects included.
pub(crate) struct AgentAssignments {
    pub(crate) identity: AgentIdentity,
    pub(crate) options: SharedAgentOptions,
}

impl ControlPlaneSubscription for AgentAssignments {
    type Output = AgentEvent;

    fn name(&self) -> &'static str {
        "agent assignments"
    }

    async fn subscribe<T: SessionsManagerTransport>(
        &self,
        transport: &T,
        scope: &ServiceScope,
    ) -> Result<ControlPlaneEventStream, SessionsManagerClientError> {
        let subscription = AssignmentSubscription::Agent(self.identity.clone());
        let options = self.options.header();
        transport
            .subscribe_assignments(scope, &subscription, options.as_deref())
            .await
    }

    fn extract(
        &self,
        event: ControlPlaneEvent,
    ) -> Result<Option<Self::Output>, SessionsManagerClientError> {
        match event {
            ControlPlaneEvent::Admission(admission) => {
                Ok(Some(AgentEvent::Admission(admission.verdict)))
            }
            event => Ok(assignment(event)?.map(AgentEvent::Assignment)),
        }
    }
}

/// An intproxy's assignments subscription, which sends the same options on every attempt,
/// reconnects included.
pub(crate) struct IntproxyAssignments {
    /// Always [`AssignmentSubscription::Intproxy`].
    pub(crate) subscription: AssignmentSubscription,
    /// The value of
    /// [`SUBSCRIPTION_OPTIONS_HEADER`](mirrord_sessions_manager_protocol::SUBSCRIPTION_OPTIONS_HEADER),
    /// or [`None`] to send no header.
    pub(crate) options: Option<String>,
    /// Set for a connection pinned to the task that its session's selection reached
    /// ([`SessionsManagerConnectInfo::assigned_replica`]). `gone` then ends the subscription with
    /// [`SessionsManagerClientError::PinnedReplicaGone`], since reconnecting can't bring that task
    /// back.
    ///
    /// [`SessionsManagerConnectInfo::assigned_replica`]: crate::SessionsManagerConnectInfo::assigned_replica
    pub(crate) ends_when_gone: bool,
}

impl ControlPlaneSubscription for IntproxyAssignments {
    type Output = ConnectionAssignment;

    fn name(&self) -> &'static str {
        "intproxy assignments"
    }

    async fn subscribe<T: SessionsManagerTransport>(
        &self,
        transport: &T,
        scope: &ServiceScope,
    ) -> Result<ControlPlaneEventStream, SessionsManagerClientError> {
        transport
            .subscribe_assignments(scope, &self.subscription, self.options.as_deref())
            .await
    }

    fn extract(
        &self,
        event: ControlPlaneEvent,
    ) -> Result<Option<Self::Output>, SessionsManagerClientError> {
        match event {
            ControlPlaneEvent::Gone if self.ends_when_gone => {
                Err(SessionsManagerClientError::PinnedReplicaGone)
            }
            event => assignment(event),
        }
    }
}

const COMPLETED_ASSIGNMENT_CAPACITY: usize = 1_024;
const COMPLETED_ASSIGNMENT_TTL: Duration = Duration::from_secs(10 * 60);
/// Bounds IDs left `Connecting` when a panicked upgrade task cannot report which assignment
/// failed. Without it, that ID would suppress every replay indefinitely.
const CONNECTING_ASSIGNMENT_TTL: Duration = Duration::from_secs(2 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AssignmentState {
    Connecting { accepted_at: Instant },
    Connected { completed_at: Instant },
}

/// Prevents an agent from acting on the same assignment more than once across control-plane
/// reconnects.
///
/// Sessions-manager can replay an assignment when an SSE subscription is reopened before it has
/// observed the agent's acknowledgement. Starting a second data-plane upgrade for that replay can
/// create two local connections for one assignment, so IDs stay registered while an upgrade is in
/// progress and after it succeeds. A failed upgrade removes its ID so sessions-manager can retry
/// it. Completed IDs expire by age and are also kept in completion order, bounding memory when the
/// server produces many assignments.
#[derive(Debug, Default)]
pub(crate) struct AssignmentRegistry {
    states: HashMap<AssignmentId, AssignmentState>,
    completed_order: VecDeque<AssignmentId>,
}

impl AssignmentRegistry {
    /// Removes every entry whose TTL has elapsed. A full scan over `states`, so callers only run
    /// it once per operation rather than repeatedly within the same call.
    fn prune_expired(&mut self, now: Instant) {
        let expired = self
            .states
            .iter()
            .filter(|(_, state)| match state {
                AssignmentState::Connected { completed_at } => {
                    now.duration_since(*completed_at) >= COMPLETED_ASSIGNMENT_TTL
                }
                AssignmentState::Connecting { accepted_at } => {
                    now.duration_since(*accepted_at) >= CONNECTING_ASSIGNMENT_TTL
                }
            })
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for id in expired {
            self.states.remove(&id);
        }
        self.completed_order
            .retain(|id| self.states.contains_key(id));
    }

    /// Evicts the oldest completed entries once the completion queue exceeds its capacity. Unlike
    /// [`Self::prune_expired`] this only touches the front of the queue, so it's cheap enough to
    /// call after every insertion.
    fn trim_completed_assignments(&mut self) {
        while self.completed_order.len() > COMPLETED_ASSIGNMENT_CAPACITY {
            let Some(id) = self.completed_order.pop_front() else {
                break;
            };
            if matches!(
                self.states.get(&id),
                Some(AssignmentState::Connected { .. })
            ) {
                self.states.remove(&id);
            }
        }
    }

    fn try_accept(&mut self, id: AssignmentId) -> bool {
        self.prune_expired(Instant::now());
        if self.states.contains_key(&id) {
            return false;
        }
        self.states.insert(
            id,
            AssignmentState::Connecting {
                accepted_at: Instant::now(),
            },
        );
        true
    }

    pub(crate) fn mark_connected(&mut self, id: &AssignmentId) {
        self.prune_expired(Instant::now());
        if self.states.contains_key(id) {
            self.states.insert(
                id.clone(),
                AssignmentState::Connected {
                    completed_at: Instant::now(),
                },
            );
            self.completed_order.push_back(id.clone());
            self.trim_completed_assignments();
        }
    }

    pub(crate) fn release_for_retry(&mut self, id: &AssignmentId) {
        self.states.remove(id);
        self.completed_order.retain(|candidate| candidate != id);
    }
}

/// Filters replayed assignments from the agent control-plane subscription.
pub(crate) struct DeduplicatingAssignmentSubscriber<T> {
    subscriber: ControlPlaneSubscriber<AgentAssignments, T>,
    assignments: AssignmentRegistry,
    retry: RetryBudget,
}

impl<T: SessionsManagerTransport> DeduplicatingAssignmentSubscriber<T> {
    pub(crate) fn new(
        transport: T,
        scope: ServiceScope,
        identity: AgentIdentity,
        options: SharedAgentOptions,
    ) -> Self {
        Self {
            subscriber: ControlPlaneSubscriber::new(
                transport,
                scope,
                AgentAssignments { identity, options },
                true,
            ),
            assignments: AssignmentRegistry::default(),
            retry: RetryBudget::new(),
        }
    }

    /// The next assignment this agent hasn't acted on yet, or the next admission verdict.
    pub(crate) async fn next(&mut self) -> Result<AgentEvent, SessionsManagerClientError> {
        loop {
            match self.subscriber.next(None).await? {
                AgentEvent::Assignment(assignment)
                    if !self
                        .assignments
                        .try_accept(assignment.assignment_id.clone()) => {}
                event => return Ok(event),
            }
        }
    }

    /// Registers again, with the options as they are now.
    ///
    /// For an option the sessions-manager reads only when the agent registers, such as the gate
    /// state.
    pub(crate) async fn resubscribe(&mut self) {
        self.subscriber.reset().await;
    }

    pub(crate) async fn retry_assignment(&mut self, assignment_id: &AssignmentId) {
        let retry_delay = self.retry.wait_next_delay().await;
        tracing::warn!(%assignment_id, ?retry_delay, "failed to connect sessions-manager data-plane, retrying assignment");
        self.assignments.release_for_retry(assignment_id);
        // Sessions-manager re-sends the assignments an agent has not claimed, under the same ids,
        // only when that agent subscribes again. Without a new subscription, the room would wait
        // out its deadline for a connection that never comes. Replays of assignments still in
        // progress are dropped by deduplication.
        self.subscriber.reset().await;
    }

    pub(crate) fn ack_connected(&mut self, assignment_id: &AssignmentId) {
        self.assignments.mark_connected(assignment_id);
        self.retry.reset();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connecting_entries_survive_pruning_within_their_ttl() {
        let mut registry = AssignmentRegistry::default();
        let id = AssignmentId::from("assignment".to_owned());
        assert!(registry.try_accept(id.clone()));
        registry.prune_expired(Instant::now() + CONNECTING_ASSIGNMENT_TTL / 2);
        assert!(!registry.try_accept(id));
    }

    #[test]
    fn connecting_entries_are_evicted_after_their_ttl_expires() {
        // Simulates an assignment whose data-plane upgrade task panicked: nothing ever calls
        // `mark_connected()` or `release_for_retry()` for it, so only TTL-based pruning can
        // reclaim the slot.
        let mut registry = AssignmentRegistry::default();
        let id = AssignmentId::from("assignment".to_owned());
        assert!(registry.try_accept(id.clone()));
        registry.prune_expired(Instant::now() + CONNECTING_ASSIGNMENT_TTL * 2);
        assert!(registry.try_accept(id));
    }

    #[test]
    fn release_for_retry_removes_connecting_entry() {
        let mut registry = AssignmentRegistry::default();
        let id = AssignmentId::from("assignment".to_owned());
        assert!(registry.try_accept(id.clone()));
        registry.release_for_retry(&id);
        assert!(registry.try_accept(id));
    }
}
