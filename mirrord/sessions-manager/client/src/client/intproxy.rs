use std::{future::Future, ops::Not, sync::Arc, time::Duration};

use mirrord_operator_websocket::connection::OperatorConnection;
use mirrord_protocol_io::Client;
use mirrord_sessions_manager_protocol::{
    AgentSelector, AssignmentSubscription, ConnectionAssignment, IntproxyIdentity,
    IntproxySubscriptionOptions, ReplicaId, ServiceScope, SubscriptionOptions,
};
use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use crate::{
    assignments::IntproxyAssignments,
    client::validate_scope,
    control_plane::subscriber::ControlPlaneSubscriber,
    credentials::{CloudTokenCredentials, LoginTokenSource},
    error::SessionsManagerClientError,
    platform::TargetPlatform,
    retry::{RetryBudget, with_deadline},
    transport::{DirectTransport, SessionsManagerEndpoint, SessionsManagerTransport},
};

/// Describes the sessions-manager control-plane subscription an intproxy opens.
///
/// The CLI hands it to the intproxy and the extproxy it spawns as JSON, so fields added later are
/// `#[serde(default)]`, and a reader ignores the fields it doesn't know.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionsManagerConnectInfo {
    /// Service scope for this control-plane registration.
    pub scope: ServiceScope,
    /// Identifies the local mirrord session this connection belongs to.
    ///
    /// Each [`IntproxyClient`] created for this session receives its own independently allocated
    /// connection identity.
    pub user_session_id: String,
    /// Optional replica constraint for routing this connection.
    pub replica_filter: Option<ReplicaId>,
    /// Restricts the agents this session may be paired with to those whose task's tags match.
    /// Only the operator-hosted sessions-manager honors it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_selector: Option<AgentSelector>,
    /// The replica the session's first connection was paired with.
    ///
    /// Among several tasks matching [`Self::agent_selector`], the sessions-manager picks one per
    /// pairing, so two connections of a session paired by selector can reach different tasks.
    /// With this set, the connection registers for this replica alone and sends no selector,
    /// which keeps it on the task the first connection reached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assigned_replica: Option<ReplicaId>,
    /// Registers the connection as an owner connection of the replaced task it reaches
    /// ([`IntproxySubscriptionOptions::task_owner`]). Set only by `mirrord up`, for the connection
    /// it keeps to each task it replaced.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub task_owner: bool,
    /// The operator login URL the run started under when the sessions-manager is the one the
    /// operator hosts; `None` for a kubeconfig or a standalone sessions-manager. A reconnect reads
    /// that login, not the one selected now, so the session stays with its operator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login_url: Option<String>,
    /// Whether the session authenticates to a standalone sessions-manager with the token
    /// `MIRRORD_SESSIONS_MANAGER_API_KEY` is exchanged for, in place of the developer's `mirrord
    /// login`: set for a `mirrord ci` session with the key set, which has no developer to log in,
    /// and for a `mirrord port-forward` that has `MIRRORD_CI_API_KEY` as well.
    /// Only a sessions-manager that admits API-key clients accepts it.
    ///
    /// The CLI decides it once, so its intproxy and extproxy present the same credential as its
    /// first connection did, each exchanging the key from its own environment
    /// ([`Self::login_tokens`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub api_key_client: bool,
}

impl SessionsManagerConnectInfo {
    /// The source of the token presented to a standalone sessions-manager: the one the
    /// environment's API key is exchanged for when [`Self::api_key_client`] is set, and the
    /// caller's `login_tokens` otherwise.
    pub fn login_tokens(
        &self,
        login_tokens: Option<Arc<dyn LoginTokenSource>>,
    ) -> Result<Option<Arc<dyn LoginTokenSource>>, SessionsManagerClientError> {
        if self.api_key_client.not() {
            return Ok(login_tokens);
        }
        let credentials = CloudTokenCredentials::from_env()?
            .ok_or(SessionsManagerClientError::ApiKeyClientWithoutApiKey)?;
        Ok(Some(Arc::new(credentials)))
    }
}

/// A data-plane connection to the agent sessions-manager paired this intproxy with.
#[derive(Debug)]
pub struct IntproxyConnection {
    pub connection: OperatorConnection<Client>,
    /// The replica of the paired agent, when the sessions-manager names it
    /// ([`ConnectionAssignment::agent_replica_id`]).
    pub agent_replica_id: Option<ReplicaId>,
    /// What the paired agent reported about its target's platform, if anything this client
    /// understands.
    pub platform: Option<TargetPlatform>,
}

/// Connects an intproxy to the data plane assigned by sessions-manager.
pub struct IntproxyClient<T = DirectTransport> {
    scope: ServiceScope,
    /// The connection id isolates this client's allocation from other intproxies in the user
    /// session while staying stable across the control-plane subscriber's SSE reconnects.
    identity: IntproxyIdentity,
    replica_filter: Option<ReplicaId>,
    /// The encoded [`IntproxySubscriptionOptions`], sent on every registration attempt.
    subscription_options: Option<String>,
    /// Whether the connection is pinned to [`SessionsManagerConnectInfo::assigned_replica`].
    pinned_by_selection: bool,
    transport: T,
}

impl IntproxyClient<DirectTransport> {
    /// Connects through the standalone sessions-manager at `endpoint`, authenticating with the
    /// developer's login token from `login_tokens`, or with the exchanged API key when
    /// [`SessionsManagerConnectInfo::api_key_client`] is set.
    pub fn new(
        connect_info: SessionsManagerConnectInfo,
        endpoint: SessionsManagerEndpoint,
        login_tokens: Option<Arc<dyn LoginTokenSource>>,
    ) -> Result<Self, SessionsManagerClientError> {
        let transport =
            DirectTransport::intproxy_from_env(endpoint, connect_info.login_tokens(login_tokens)?)?;
        Self::with_transport(connect_info, transport)
    }
}

impl<T: SessionsManagerTransport> IntproxyClient<T> {
    pub fn with_transport(
        connect_info: SessionsManagerConnectInfo,
        transport: T,
    ) -> Result<Self, SessionsManagerClientError> {
        let pinned_by_selection = connect_info.assigned_replica.is_some();
        let (replica_filter, agent_selector) = match connect_info.assigned_replica {
            Some(replica) => (Some(replica), None),
            None => (connect_info.replica_filter, connect_info.agent_selector),
        };
        let options = IntproxySubscriptionOptions {
            agent_selector,
            watch: None,
            task_owner: connect_info.task_owner,
        };
        // A registration with nothing to ask sends no header, as clients did before it existed.
        let subscription_options =
            (options != IntproxySubscriptionOptions::default()).then(|| options.encode());

        Ok(Self {
            scope: validate_scope(connect_info.scope)?,
            identity: IntproxyIdentity {
                user_session_id: connect_info.user_session_id,
                intproxy_connection_id: uuid::Uuid::new_v4().to_string(),
            },
            replica_filter,
            subscription_options,
            pinned_by_selection,
            transport,
        })
    }

    /// Waits for an assignment and connects to the data plane it names, retrying within `timeout`.
    ///
    /// The returned connection exposes incoming daemon messages and accepts typed client messages
    /// or pre-encoded binary payloads, allowing callers to drive its [`futures::Sink`] and
    /// [`futures::Stream`] implementations directly.
    ///
    /// Also returns the replica of the agent the connection was paired with, when the
    /// sessions-manager names it. A caller that opens more connections for the session passes it
    /// as [`SessionsManagerConnectInfo::assigned_replica`], so they reach the same agent.
    pub async fn connect(
        &self,
        timeout: Duration,
    ) -> Result<IntproxyConnection, SessionsManagerClientError> {
        let deadline = Instant::now() + timeout;
        self.retry(deadline, || self.connect_once(deadline)).await
    }

    /// Retries `attempt` with backoff until it succeeds or `deadline` expires.
    async fn retry<F, Fut, R>(
        &self,
        deadline: Instant,
        attempt: F,
    ) -> Result<R, SessionsManagerClientError>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<R, SessionsManagerClientError>>,
    {
        RetryBudget::new()
            .run_until(
                Some(deadline),
                attempt,
                |error: &SessionsManagerClientError| {
                    let retryable = error.is_retryable();
                    if retryable {
                        tracing::warn!(%error, "sessions-manager intproxy setup failed, retrying");
                    }
                    retryable
                },
            )
            .await
    }

    async fn connect_once(
        &self,
        deadline: Instant,
    ) -> Result<IntproxyConnection, SessionsManagerClientError> {
        let mut assignment = self.next_assignment(deadline).await?;
        let agent_replica_id = assignment.agent_replica_id.take();
        let platform = assignment
            .agent_metadata
            .as_ref()
            .and_then(TargetPlatform::from_metadata);
        tracing::debug!(
            agent_metadata = ?assignment.agent_metadata,
            ?platform,
            "Received an assignment from sessions-manager"
        );

        let connection = with_deadline(
            Some(self.connect_deadline(deadline)),
            self.transport.connect_data_plane(assignment),
        )
        .await??;

        Ok(IntproxyConnection {
            connection,
            agent_replica_id,
            platform,
        })
    }

    async fn next_assignment(
        &self,
        deadline: Instant,
    ) -> Result<ConnectionAssignment, SessionsManagerClientError> {
        let mut assignments = ControlPlaneSubscriber::new(
            self.transport.clone(),
            self.scope.clone(),
            IntproxyAssignments {
                subscription: AssignmentSubscription::Intproxy {
                    identity: self.identity.clone(),
                    agent_replica_filter: self.replica_filter.clone(),
                },
                options: self.subscription_options.clone(),
                ends_when_gone: self.pinned_by_selection,
            },
            false,
        );
        assignments.next(Some(deadline)).await
    }

    /// Note: if `deadline` has already passed, the remaining time is zero and the returned
    /// deadline is the current time. The subsequent `with_deadline` call will immediately time
    /// out, which is the desired behavior. No explicit deadline check is needed.
    fn connect_deadline(&self, deadline: Instant) -> Instant {
        let remaining = deadline.saturating_duration_since(Instant::now());
        Instant::now() + remaining.min(self.transport.connect_timeout())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, Mutex},
        time::Duration,
    };

    use mirrord_operator_websocket::connection::OperatorConnection;
    use mirrord_protocol_io::ProtocolEndpoint;
    use mirrord_sessions_manager_protocol::{
        AgentSelector, AssignmentSubscription, ConnectionAssignment, IntproxyIdentity,
        IntproxySubscriptionOptions, ReplicaId, ServiceScope, SubscriptionOptions,
    };
    use tokio::time::Instant;

    use super::{IntproxyClient, SessionsManagerConnectInfo};
    use futures::StreamExt;

    use crate::{
        control_plane::{ControlPlaneEvent, ControlPlaneEventStream},
        error::SessionsManagerClientError,
        transport::SessionsManagerTransport,
    };

    /// A registration with its options header.
    type Registration = (AssignmentSubscription, Option<String>);

    /// Records each registration, and refuses it.
    #[derive(Clone, Default)]
    struct RecordingTransport {
        registrations: Arc<Mutex<Vec<Registration>>>,
    }

    impl SessionsManagerTransport for RecordingTransport {
        async fn subscribe_assignments(
            &self,
            _scope: &ServiceScope,
            subscription: &AssignmentSubscription,
            subscription_options: Option<&str>,
        ) -> Result<ControlPlaneEventStream, SessionsManagerClientError> {
            self.registrations.lock().unwrap().push((
                subscription.clone(),
                subscription_options.map(str::to_owned),
            ));
            Err(SessionsManagerClientError::SubscriptionRefused(
                "recorded".to_owned(),
            ))
        }

        async fn connect_data_plane<E: ProtocolEndpoint + Send + Unpin + 'static>(
            &self,
            _assignment: ConnectionAssignment,
        ) -> Result<OperatorConnection<E>, SessionsManagerClientError> {
            unreachable!("every registration is refused")
        }
    }

    /// The replica filter and the options header of the registration a client makes for a
    /// session with a selector and `assigned_replica`.
    async fn registration(
        assigned_replica: Option<ReplicaId>,
    ) -> (Option<ReplicaId>, Option<String>) {
        let transport = RecordingTransport::default();
        let client = IntproxyClient::with_transport(
            SessionsManagerConnectInfo {
                scope: ServiceScope {
                    environment: "staging".to_owned(),
                    service: "api".to_owned(),
                },
                user_session_id: "session".to_owned(),
                replica_filter: None,
                agent_selector: Some(selector()),
                assigned_replica,
                task_owner: false,
                login_url: None,
                api_key_client: false,
            },
            transport.clone(),
        )
        .unwrap();
        let _ = client
            .next_assignment(Instant::now() + Duration::from_secs(5))
            .await;

        let (subscription, options) = transport.registrations.lock().unwrap().remove(0);
        let AssignmentSubscription::Intproxy {
            agent_replica_filter,
            ..
        } = subscription
        else {
            panic!("an intproxy client registers as an intproxy");
        };
        (agent_replica_filter, options)
    }

    fn selector() -> AgentSelector {
        AgentSelector {
            tag_filter: Some([("company_id".to_owned(), "^1234$".to_owned())].into()),
            jq_filter: None,
        }
    }

    /// Before the session's first pairing, a connection registers by selector.
    #[tokio::test]
    async fn an_unpinned_connection_sends_its_selector() {
        let expected = IntproxySubscriptionOptions {
            agent_selector: Some(selector()),
            ..Default::default()
        }
        .encode();
        assert_eq!(registration(None).await, (None, Some(expected)));
    }

    /// Once the session's first connection reached a task, later ones register for its replica
    /// alone, so that they reach the same task even when several match the selector.
    #[tokio::test]
    async fn a_pinned_connection_names_its_replica_and_sends_no_selector() {
        let replica = ReplicaId::new("task-a");
        assert_eq!(
            registration(Some(replica.clone())).await,
            (Some(replica), None)
        );
    }

    fn new_identity(user_session_id: String) -> IntproxyIdentity {
        IntproxyIdentity {
            user_session_id,
            intproxy_connection_id: uuid::Uuid::new_v4().to_string(),
        }
    }

    /// Sends `gone` on every registration, and nothing after it.
    #[derive(Clone)]
    struct GoneTransport;

    impl SessionsManagerTransport for GoneTransport {
        async fn subscribe_assignments(
            &self,
            _scope: &ServiceScope,
            _subscription: &AssignmentSubscription,
            _subscription_options: Option<&str>,
        ) -> Result<ControlPlaneEventStream, SessionsManagerClientError> {
            let events = futures::stream::iter([Ok(ControlPlaneEvent::Gone)])
                .chain(futures::stream::pending());
            let (_activity_tx, activity_rx) = tokio::sync::watch::channel(Instant::now());
            Ok(ControlPlaneEventStream::new(Box::pin(events), activity_rx))
        }

        async fn connect_data_plane<E: ProtocolEndpoint + Send + Unpin + 'static>(
            &self,
            _assignment: ConnectionAssignment,
        ) -> Result<OperatorConnection<E>, SessionsManagerClientError> {
            unreachable!("no assignment is sent")
        }
    }

    /// `gone` ends a connection pinned to the task its session's selection reached. A replica the
    /// user named may get an agent later, so a connection pinned to it keeps waiting.
    #[tokio::test(start_paused = true)]
    async fn gone_ends_only_a_connection_pinned_by_selection() {
        let replica = ReplicaId::new("task-a");
        for (assigned_replica, replica_filter) in
            [(Some(replica.clone()), None), (None, Some(replica.clone()))]
        {
            let pinned_by_selection = assigned_replica.is_some();
            let client = IntproxyClient::with_transport(
                SessionsManagerConnectInfo {
                    scope: ServiceScope {
                        environment: "staging".to_owned(),
                        service: "api".to_owned(),
                    },
                    user_session_id: "session".to_owned(),
                    replica_filter,
                    agent_selector: None,
                    assigned_replica,
                    task_owner: false,
                    login_url: None,
                    api_key_client: false,
                },
                GoneTransport,
            )
            .unwrap();
            let result = client
                .next_assignment(Instant::now() + Duration::from_secs(5))
                .await;
            assert_eq!(
                matches!(result, Err(SessionsManagerClientError::PinnedReplicaGone)),
                pinned_by_selection,
            );
        }
    }

    #[test]
    fn connection_identity_preserves_its_user_session_and_is_unique() {
        let first = new_identity("session".to_owned());
        let second = new_identity("session".to_owned());

        assert_eq!(first.user_session_id, "session");
        assert_eq!(second.user_session_id, "session");
        assert_ne!(first.intproxy_connection_id, second.intproxy_connection_id);
    }
}
