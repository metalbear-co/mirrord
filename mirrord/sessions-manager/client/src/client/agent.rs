use std::sync::Arc;

use mirrord_protocol_io::{Agent, Connection};
use mirrord_sessions_manager_protocol::{
    AdmissionVerdict, AgentIdentity, AgentMetadata, AgentSubscriptionOptions, AssignmentId,
    AwsBatchJob, ConnectionAssignment, GateState, ReplicaId, ServiceScope,
};
use tokio::{
    sync::{Notify, mpsc},
    task::{JoinHandle, JoinSet},
};
use tokio_util::sync::CancellationToken;

use crate::{
    assignments::{AgentEvent, DeduplicatingAssignmentSubscriber, SharedAgentOptions},
    client::validate_scope,
    error::SessionsManagerClientError,
    retry::with_deadline,
    transport::SessionsManagerTransport,
};

const CONNECTIONS_QUEUE_CAPACITY: usize = 1024;
const QUEUE_WARNING_THRESHOLDS: &[usize] = &[128, 256, 512, 1024];
/// The sessions-manager sends one verdict per registration with a pending gate, and the agent acts
/// on the first, so only a burst of re-registrations ever queues more than one.
const VERDICTS_QUEUE_CAPACITY: usize = 8;

/// Registers an agent replica with sessions-manager and runs its control plane in the
/// background, handing out each data-plane connection it establishes.
///
/// Dropping the client shuts the control plane down.
pub struct AgentClient {
    receiver: mpsc::Receiver<AssignedConnection>,
    /// Handed out once by [`Self::take_gate`], and only to a client started with a gate.
    gate: Option<AgentGate>,
    cancellation: CancellationToken,
    task: Option<JoinHandle<Result<(), SessionsManagerClientError>>>,
}

/// A data-plane connection the sessions-manager assigned to the agent, with what its assignment
/// said about the intproxy on the other end.
pub struct AssignedConnection {
    pub connection: Connection<Agent>,
    /// The intproxy registered as an owner connection of the agent's replaced task
    /// ([`ConnectionAssignment::task_owner`]).
    pub task_owner: bool,
}

/// The admission gate of an agent whose task's application waits before `main` for a verdict.
///
/// The agent decides what its gate is, and this handle is how it tells the sessions-manager and
/// hears the verdict. The sessions-manager reads the gate state only when the agent registers, so
/// [`Self::set`] applies from the next subscription on, and [`Self::resubscribe`] makes that
/// happen at once when the sessions-manager has to learn the new state: when the agent withdraws
/// its gate, so that a hold the sessions-manager took on the task ends, and when the task is held,
/// since the sessions-manager tells the developer's watch that it replaced the task only once the
/// agent registers with [`GateState::Held`].
pub struct AgentGate {
    options: SharedAgentOptions,
    /// [`AgentGate`] --requests to register again--> [`AgentClient::run_loop`]
    resubscribe: Arc<Notify>,
    /// [`AgentClient::run_loop`] --verdicts received on the assignments subscription--> agent
    verdict_rx: mpsc::Receiver<AdmissionVerdict>,
}

impl AgentGate {
    /// The next verdict the sessions-manager sent, in the order they came. [`None`] once the
    /// control plane is over.
    pub async fn verdict(&mut self) -> Option<AdmissionVerdict> {
        self.verdict_rx.recv().await
    }

    /// Sets the gate state that every later subscription sends, reconnects included.
    pub fn set(&self, gate: Option<GateState>) {
        self.options.set_gate(gate);
    }

    /// Makes the control plane register again now, with the state [`Self::set`] last set.
    pub fn resubscribe(&self) {
        self.resubscribe.notify_one();
    }
}

impl AgentClient {
    /// Spawns the control-plane task, so this must be called within a Tokio runtime.
    ///
    /// `aws_batch` is the AWS Batch job of the agent's task, sent on every subscription so that
    /// the operator can look up the job's tags and select the task by them. Without it the agent
    /// registers as agents that predate task selection do, and never matches a selector.
    ///
    /// `gate` is the state of the task's admission gate the first subscription sends. With one,
    /// [`Self::take_gate`] hands out the [`AgentGate`] that receives the verdict and changes the
    /// state. Without one, the agent registers as agents that predate admission do.
    ///
    /// `metadata` is passed on to every intproxy this agent pairs with. It is fixed for the
    /// client's lifetime, like the `agent_instance_id` each call generates, so sessions-manager
    /// never sees one instance change its metadata.
    ///
    /// `cancellation` shuts the control plane down when fired, as does [`Self::shutdown`].
    pub fn start<T: SessionsManagerTransport>(
        scope: ServiceScope,
        replica_id: ReplicaId,
        aws_batch: Option<AwsBatchJob>,
        gate: Option<GateState>,
        metadata: Option<AgentMetadata>,
        transport: T,
        cancellation: impl Into<Option<CancellationToken>>,
    ) -> Result<Self, SessionsManagerClientError> {
        let scope = validate_scope(scope)?;
        let identity = AgentIdentity::new(replica_id);
        let options = SharedAgentOptions::new(AgentSubscriptionOptions {
            aws_batch,
            gate,
            metadata,
        });
        let cancellation = cancellation.into().unwrap_or_default();
        let (sender, receiver) = mpsc::channel(CONNECTIONS_QUEUE_CAPACITY);
        let queue = QueueSender { sender };
        let resubscribe = Arc::new(Notify::new());
        let (verdict_tx, verdict_rx) = mpsc::channel(VERDICTS_QUEUE_CAPACITY);

        let task = tokio::spawn(Self::run(
            transport,
            scope,
            identity,
            options.clone(),
            queue,
            GateEvents {
                resubscribe: resubscribe.clone(),
                verdict_tx,
            },
            cancellation.clone(),
        ));

        Ok(Self {
            receiver,
            gate: gate.map(|_| AgentGate {
                options,
                resubscribe,
                verdict_rx,
            }),
            cancellation,
            task: Some(task),
        })
    }

    /// The handle to the admission gate, for a client started with one. [`None`] for a client
    /// started without a gate, and after the first call.
    pub fn take_gate(&mut self) -> Option<AgentGate> {
        self.gate.take()
    }

    /// Shuts the control plane down when `cancellation` fires, by dropping [`Self::run_loop`]
    /// wherever it happens to be suspended.
    ///
    /// This is the only place the token is observed. Everything below is plain polling — dropping
    /// the loop future also drops its [`JoinSet`], which aborts any data-plane upgrade still in
    /// flight.
    async fn run<T: SessionsManagerTransport>(
        transport: T,
        scope: ServiceScope,
        identity: AgentIdentity,
        options: SharedAgentOptions,
        queue: QueueSender,
        gate_events: GateEvents,
        cancellation: CancellationToken,
    ) -> Result<(), SessionsManagerClientError> {
        tokio::select! {
            _ = cancellation.cancelled() => Ok(()),
            result = Self::run_loop(transport, scope, identity, options, queue, gate_events) => {
                result
            }
        }
    }

    async fn run_loop<T: SessionsManagerTransport>(
        transport: T,
        scope: ServiceScope,
        identity: AgentIdentity,
        options: SharedAgentOptions,
        queue: QueueSender,
        gate_events: GateEvents,
    ) -> Result<(), SessionsManagerClientError> {
        let mut dataplane_upgrades = JoinSet::new();
        let mut assignments_subscriber =
            DeduplicatingAssignmentSubscriber::new(transport.clone(), scope, identity, options);

        let result = loop {
            tokio::select! {
                event = assignments_subscriber.next() => match event {
                    Ok(AgentEvent::Assignment(assignment)) => Self::spawn_upgrade_task(
                        &mut dataplane_upgrades,
                        transport.clone(),
                        assignment,
                    ),
                    Ok(AgentEvent::Admission(verdict)) => {
                        if gate_events.verdict_tx.try_send(verdict).is_err() {
                            tracing::debug!(
                                ?verdict,
                                "dropping an admission verdict the agent doesn't wait for"
                            );
                        }
                    }
                    Err(error) => break Err(error),
                },
                _ = gate_events.resubscribe.notified() => {
                    assignments_subscriber.resubscribe().await;
                }
                result = dataplane_upgrades.join_next(), if !dataplane_upgrades.is_empty() => {
                    match result {
                        Some(Ok((assignment_id, Ok(connection)))) => {
                            assignments_subscriber.ack_connected(&assignment_id);
                            match queue.try_send(connection) {
                                Ok(()) => {}
                                Err(QueueSendError::Closed) => {
                                    tracing::debug!(
                                        "sessions-manager control-plane receiver dropped"
                                    );
                                    break Ok(());
                                }
                                Err(QueueSendError::Full) => {
                                    tracing::error!(
                                        queue_size = CONNECTIONS_QUEUE_CAPACITY,
                                        "sessions-manager data-plane connections queue full, retrying assignment"
                                    );
                                    assignments_subscriber.retry_assignment(&assignment_id).await;
                                }
                            }
                        }
                        Some(Ok((assignment_id, Err(error)))) => {
                            tracing::warn!(%assignment_id, %error, "failed to connect sessions-manager data plane");
                            assignments_subscriber.retry_assignment(&assignment_id).await;
                        }
                        Some(Err(error)) if !error.is_cancelled() => {
                            tracing::warn!(%error, "sessions-manager data-plane task failed");
                        }
                        _ => {}
                    }
                }
            }
        };

        dataplane_upgrades.abort_all();
        while dataplane_upgrades.join_next().await.is_some() {}
        result
    }

    fn spawn_upgrade_task<T: SessionsManagerTransport>(
        dataplane_upgrades: &mut JoinSet<(
            AssignmentId,
            Result<AssignedConnection, SessionsManagerClientError>,
        )>,
        transport: T,
        assignment: ConnectionAssignment,
    ) {
        let assignment_id = assignment.assignment_id.clone();
        let task_owner = assignment.task_owner;
        dataplane_upgrades.spawn(async move {
            let deadline = tokio::time::Instant::now() + transport.connect_timeout();
            let result = with_deadline(
                Some(deadline),
                transport.connect_data_plane::<Agent>(assignment),
            )
            .await
            .flatten()
            .map(|channel| AssignedConnection {
                connection: Connection::from_channel(channel),
                task_owner,
            });
            (assignment_id, result)
        });

        let depth = dataplane_upgrades.len();
        warn_if_threshold_reached(depth, "upgrades are accumulating");
    }

    pub async fn recv(&mut self) -> Option<AssignedConnection> {
        self.receiver.recv().await
    }

    pub async fn wait(&mut self) -> Result<(), SessionsManagerClientError> {
        let task = self
            .task
            .take()
            .ok_or(SessionsManagerClientError::AlreadyShutdown)?;
        task.await.map_err(|e| {
            if e.is_panic() {
                SessionsManagerClientError::TaskPanicked
            } else {
                SessionsManagerClientError::TaskCancelled
            }
        })?
    }

    pub async fn shutdown(&mut self) -> Result<(), SessionsManagerClientError> {
        self.cancellation.cancel();
        self.wait().await
    }
}

impl Drop for AgentClient {
    fn drop(&mut self) {
        self.cancellation.cancel();
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

fn warn_if_threshold_reached(depth: usize, context: &str) {
    if QUEUE_WARNING_THRESHOLDS.contains(&depth) {
        tracing::warn!(depth, "sessions-manager data-plane {}", context);
    }
}

/// The control plane's side of an [`AgentGate`].
struct GateEvents {
    /// [`AgentGate`] --requests to register again--> [`AgentClient::run_loop`]
    resubscribe: Arc<Notify>,
    /// [`AgentClient::run_loop`] --verdicts received on the assignments subscription-->
    /// [`AgentGate`]
    verdict_tx: mpsc::Sender<AdmissionVerdict>,
}

enum QueueSendError {
    Full,
    Closed,
}

/// Sends established data-plane connections to the control-plane consumer.
struct QueueSender {
    sender: mpsc::Sender<AssignedConnection>,
}

impl QueueSender {
    fn try_send(&self, connection: AssignedConnection) -> Result<(), QueueSendError> {
        match self.sender.try_send(connection) {
            Ok(()) => {
                // `capacity()` is permits still free, so what's occupied is what's queued.
                let depth = self.sender.max_capacity() - self.sender.capacity();
                warn_if_threshold_reached(depth, "connections queue at capacity");
                Ok(())
            }
            Err(mpsc::error::TrySendError::Full(_)) => Err(QueueSendError::Full),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(QueueSendError::Closed),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };

    use bytes::Bytes;
    use futures::{StreamExt, stream};
    use http_body_util::{BodyExt, Empty};
    use hyper::Request;
    use hyper_util::rt::TokioIo;
    use mirrord_operator_websocket::{
        connection::OperatorConnection,
        upgrade::{BoxError, UpgradeContract, connect_ws_direct},
    };
    use mirrord_protocol_io::ProtocolEndpoint;
    use mirrord_sessions_manager_protocol::AssignmentSubscription;
    use tokio::{sync::watch, time::Instant};

    use super::*;
    use crate::control_plane::{ControlPlaneEvent, ControlPlaneEventStream};

    /// Offers the same assignment on every subscription and upgrades it over an in-memory
    /// WebSocket, so the agent control plane runs end to end without a sessions-manager.
    ///
    /// Re-offering on every subscription mirrors sessions-manager, which re-sends an agent's
    /// unclaimed assignments when it subscribes again.
    #[derive(Clone, Default)]
    struct MockTransport {
        /// Every subscription opened, in order.
        subscriptions: Arc<Mutex<Vec<AssignmentSubscription>>>,
        fail_next_dial: Arc<AtomicBool>,
    }

    impl SessionsManagerTransport for MockTransport {
        async fn subscribe_assignments(
            &self,
            _scope: &ServiceScope,
            subscription: &AssignmentSubscription,
            _subscription_options: Option<&str>,
        ) -> Result<ControlPlaneEventStream, SessionsManagerClientError> {
            self.subscriptions
                .lock()
                .unwrap()
                .push(subscription.clone());
            let assignment = serde_json::from_value(serde_json::json!({
                "assignment_id": "assignment-1",
                "data_plane_endpoint": "/ws/assignment-1",
                "authorization": "Bearer test",
            }))?;
            let events = stream::iter([Ok(ControlPlaneEvent::Assignment(assignment))])
                .chain(stream::pending());
            let (_activity_tx, activity_rx) = watch::channel(Instant::now());
            Ok(ControlPlaneEventStream::new(Box::pin(events), activity_rx))
        }

        async fn connect_data_plane<E: ProtocolEndpoint + Send + Unpin + 'static>(
            &self,
            _assignment: ConnectionAssignment,
        ) -> Result<OperatorConnection<E>, SessionsManagerClientError> {
            if self.fail_next_dial.swap(false, Ordering::SeqCst) {
                return Err(SessionsManagerClientError::HttpStatus(
                    reqwest::StatusCode::SERVICE_UNAVAILABLE,
                ));
            }

            let (client_io, server_io) = tokio::io::duplex(64 * 1024);
            tokio::spawn(async move {
                let _socket = tokio_tungstenite::accept_async(server_io).await.unwrap();
                std::future::pending::<()>().await;
            });

            let request = Request::get("http://sessions-manager.test/ws/assignment-1")
                .body(Vec::new())
                .unwrap();
            let socket = connect_ws_direct(request, UpgradeContract::Direct, |request| async {
                let (mut sender, connection) =
                    hyper::client::conn::http1::handshake(TokioIo::new(client_io))
                        .await
                        .map_err(|error| Box::new(error) as BoxError)?;
                tokio::spawn(connection.with_upgrades());
                let response = sender
                    .send_request(request.map(|_| Empty::<Bytes>::new()))
                    .await
                    .map_err(|error| Box::new(error) as BoxError)?;
                Ok(response.map(|body| {
                    body.map_err(|error| Box::new(error) as BoxError)
                        .boxed_unsync()
                }))
            })
            .await?;

            Ok(OperatorConnection::new(socket))
        }
    }

    /// The client spawns its control-plane loop and upgrade tasks generically over the transport,
    /// so this also guards that a transport's futures stay `Send`.
    #[tokio::test]
    async fn control_plane_delivers_connection_from_transport() {
        let scope = ServiceScope {
            environment: "test".to_owned(),
            service: "test".to_owned(),
        };
        let mut client = AgentClient::start(
            scope,
            "replica-a".to_owned().into(),
            None,
            None,
            None,
            MockTransport::default(),
            None,
        )
        .unwrap();

        let connection = tokio::time::timeout(Duration::from_secs(10), client.recv())
            .await
            .expect("control plane delivered a connection in time");
        assert!(connection.is_some());

        tokio::time::timeout(Duration::from_secs(10), client.shutdown())
            .await
            .expect("control plane shut down in time")
            .unwrap();
    }

    /// The server keeps an unclaimed assignment until its room's deadline but re-sends it only to
    /// a new subscription, so a failed dial must be followed by one. That subscription has to
    /// carry the same agent identity: a new `agent_instance_id` reads as a new agent process, and
    /// the server would end the rooms of the old one.
    #[tokio::test]
    async fn failed_dial_resubscribes_and_connects_the_replayed_assignment() {
        let scope = ServiceScope {
            environment: "test".to_owned(),
            service: "test".to_owned(),
        };
        let transport = MockTransport::default();
        transport.fail_next_dial.store(true, Ordering::SeqCst);
        let mut client = AgentClient::start(
            scope,
            "replica-a".to_owned().into(),
            None,
            None,
            None,
            transport.clone(),
            None,
        )
        .unwrap();

        let connection = tokio::time::timeout(Duration::from_secs(10), client.recv())
            .await
            .expect("control plane delivered a connection in time");
        assert!(connection.is_some());
        {
            let subscriptions = transport.subscriptions.lock().unwrap();
            let [first, second] = subscriptions.as_slice() else {
                panic!("expected exactly two subscriptions, got {subscriptions:?}");
            };
            assert_eq!(first, second);
        }

        tokio::time::timeout(Duration::from_secs(10), client.shutdown())
            .await
            .expect("control plane shut down in time")
            .unwrap();
    }
}
