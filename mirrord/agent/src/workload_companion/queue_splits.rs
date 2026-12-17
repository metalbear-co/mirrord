//! The workload companion's part in splitting the queues of its service.
//!
//! When the task definition declares queues that developers may split ([`SPLIT_QUEUES_ENV`]), the
//! bootstrap holds the application before `main`, and the companion:
//!
//! 1. tells the sessions-manager which queues the application reads and that it waits;
//! 2. relays the addresses that come back to the bootstrap, which sets them in the application's
//!    environment;
//! 3. stays connected for as long as the task runs, saying which addresses the application got.
//!
//! The last part is how the resource manager knows that a temporary queue still has a reader, so
//! it never deletes a queue under a running application.
//!
//! An application that gets no answer in time starts with the queues of its task definition. It
//! then takes messages a developer's filter would have matched, until the resource manager sees
//! what it reads and restarts the service.

use std::{collections::BTreeMap, convert::Infallible, path::PathBuf, time::Duration};

use mirrord_remote_layer_protocol::{
    QUEUE_GATE_MARGIN, QUEUE_GATE_SOCKET_ENV, QUEUE_GATE_TIMEOUT, QueueGateAck, QueueGateMessage,
};
use mirrord_sessions_manager_client::{
    AppAddresses, AppQueue, AppQueuesSocket, AppReplica, DirectTransport, QueueDeclaration,
    ReplicaId, ReplicaState, SPLIT_QUEUES_ENV, ServiceScope, SessionsManagerClientError,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    time::{Instant, sleep, timeout_at},
};

use super::replica_id::resolve_app_platform;

/// How long the companion waits before it connects again, the first time and at most.
const RECONNECT_DELAY: Duration = Duration::from_millis(250);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(30);

/// The queues the application declares, with the addresses of its task definition. The companion
/// inherits the application's environment, so it reads them from its own.
///
/// Empty when the variable is unset or can't be used, which is logged. The application then runs
/// as it would without queue splitting.
fn declared_queues() -> Vec<AppQueue> {
    let Some(declarations) = std::env::var_os(SPLIT_QUEUES_ENV) else {
        return Vec::new();
    };
    let declarations =
        match serde_json::from_str::<Vec<QueueDeclaration>>(&declarations.to_string_lossy()) {
            Ok(declarations) => declarations,
            Err(error) => {
                tracing::error!(
                    %error,
                    "{SPLIT_QUEUES_ENV} is not a JSON array of `id`, `kind` and `env`, so this \
                     service's queues can't be split"
                );
                return Vec::new();
            }
        };

    declarations
        .into_iter()
        .filter_map(|declaration| match std::env::var(&declaration.env) {
            Ok(address) => Some(AppQueue {
                declaration,
                address,
            }),
            Err(error) => {
                tracing::error!(
                    %error,
                    queue = declaration.id,
                    variable = declaration.env,
                    "{SPLIT_QUEUES_ENV} names a variable that this task doesn't have, so the \
                     queue can't be split"
                );
                None
            }
        })
        .collect()
}

/// The companion's connection to the bootstrap that holds the application.
struct QueueGate {
    socket: UnixStream,
    /// Past it, addresses no longer reach the application.
    deadline: Instant,
}

impl QueueGate {
    /// [`None`] when nothing holds the application, or it can't be reached.
    async fn connect() -> Option<Self> {
        let path = PathBuf::from(std::env::var_os(QUEUE_GATE_SOCKET_ENV)?);
        match UnixStream::connect(&path).await {
            Ok(socket) => Some(Self {
                socket,
                deadline: Instant::now() + QUEUE_GATE_TIMEOUT.saturating_sub(QUEUE_GATE_MARGIN),
            }),
            Err(error) => {
                tracing::warn!(
                    %error,
                    path = %path.display(),
                    "Failed to connect to the queue gate, so the application reads the queues of \
                     its task definition"
                );
                None
            }
        }
    }

    /// Starts the application with `addresses`, and returns those it has.
    async fn start(
        mut self,
        queues: &[AppQueue],
        mut addresses: BTreeMap<String, String>,
    ) -> BTreeMap<String, String> {
        // Only what the task declared, whatever the answer names.
        let mut lines = String::new();
        addresses.retain(|id, address| {
            let message = queues
                .iter()
                .find(|queue| queue.declaration.id == *id)
                .and_then(|queue| QueueGateMessage::set(&queue.declaration.env, address));
            match message {
                Some(message) => {
                    lines.push_str(&format!("{message}\n"));
                    true
                }
                None => {
                    tracing::warn!(queue = id, "Ignoring an unusable queue address");
                    false
                }
            }
        });
        lines.push_str(&format!("{}\n", QueueGateMessage::Start));

        match self.exchange(&lines).await {
            Ok(true) => addresses,
            Ok(false) => {
                tracing::warn!(
                    "The bootstrap didn't confirm the queue addresses, so the application reads \
                     the queues of its task definition"
                );
                BTreeMap::new()
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    "The queue gate broke off, so the application reads the queues of its task \
                     definition"
                );
                BTreeMap::new()
            }
        }
    }

    /// Writes `lines`, and waits until the bootstrap confirms them or closes the socket, which it
    /// does before it starts the application without them.
    async fn exchange(&mut self, lines: &str) -> std::io::Result<bool> {
        self.socket.write_all(lines.as_bytes()).await?;
        let mut answers = BufReader::new(&mut self.socket).lines();
        while let Some(line) = answers.next_line().await? {
            if line.trim().parse() == Ok(QueueGateAck::Applied) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Reports the application's queues for as long as the task runs, and starts the application with
/// the addresses the sessions-manager answers.
///
/// `transport` is [`None`] for the sessions-manager the operator hosts, which splits no queues of
/// serverless services.
pub(crate) async fn run(
    scope: ServiceScope,
    replica_id: ReplicaId,
    transport: Option<DirectTransport>,
) {
    // Connected first, since the bootstrap waits for this connection and counts from it.
    let gate = QueueGate::connect().await;
    let queues = declared_queues();
    let Some(transport) = transport.filter(|_| !queues.is_empty()) else {
        tracing::warn!(
            "This service's queues can't be split: {SPLIT_QUEUES_ENV} declares no usable queue, or \
             the sessions-manager is the one the mirrord operator hosts"
        );
        if let Some(gate) = gate {
            gate.start(&queues, BTreeMap::new()).await;
        }
        return;
    };
    let mut companion = QueueCompanion {
        replica: AppReplica {
            platform: resolve_app_platform().await,
            queues,
            state: match gate {
                Some(_) => ReplicaState::Waiting,
                None => ReplicaState::Started {
                    addresses: BTreeMap::new(),
                },
            },
        },
        scope,
        replica_id,
        transport,
    };

    let mut socket = None;
    if let Some(gate) = gate {
        let addresses = match timeout_at(gate.deadline, companion.ask()).await {
            Ok((answered, answer)) => {
                socket = Some(answered);
                answer.addresses
            }
            Err(_) => {
                tracing::warn!(
                    "Nobody said which queues to read in time, so the application starts with the \
                     queues of its task definition"
                );
                BTreeMap::new()
            }
        };
        let addresses = gate.start(&companion.replica.queues, addresses).await;
        tracing::info!(
            redirected_queues = ?addresses.keys().collect::<Vec<_>>(),
            "Started the application"
        );
        companion.replica.state = ReplicaState::Started { addresses };
    }

    companion.report(socket).await;
}

struct QueueCompanion {
    scope: ServiceScope,
    replica_id: ReplicaId,
    replica: AppReplica,
    transport: DirectTransport,
}

impl QueueCompanion {
    /// Asks for the addresses of the waiting application, connecting again until they come, so
    /// the caller bounds the wait.
    async fn ask(&self) -> (AppQueuesSocket, AppAddresses) {
        let mut delay = RECONNECT_DELAY;
        loop {
            let answered = async {
                let mut socket = self.connect().await?;
                let addresses = socket.recv().await?;
                Ok::<_, SessionsManagerClientError>((socket, addresses))
            };
            match answered.await {
                Ok(answered) => return answered,
                Err(error) => tracing::debug!(%error, "Failed to ask for queue addresses"),
            }
            sleep(delay).await;
            delay = (delay * 2).min(MAX_RECONNECT_DELAY);
        }
    }

    /// Keeps the sessions-manager informed about the started application until the task ends,
    /// starting on `socket` when it is open.
    async fn report(&self, mut socket: Option<AppQueuesSocket>) {
        let mut delay = RECONNECT_DELAY;
        loop {
            let connected_at = Instant::now();
            let Err(error) = self.hold(socket.take()).await;
            if matches!(error, SessionsManagerClientError::QueueSplitsNotServed) {
                tracing::warn!(%error, "This service's queues can't be split");
                return;
            }
            if connected_at.elapsed() > MAX_RECONNECT_DELAY {
                delay = RECONNECT_DELAY;
            }
            tracing::debug!(%error, ?delay, "Lost the queue splitting connection, reconnecting");
            sleep(delay).await;
            delay = (delay * 2).min(MAX_RECONNECT_DELAY);
        }
    }

    /// Says what the started application reads, and stays connected until that fails.
    async fn hold(
        &self,
        socket: Option<AppQueuesSocket>,
    ) -> Result<Infallible, SessionsManagerClientError> {
        let mut socket = match socket {
            Some(mut socket) => {
                socket.send(&self.replica).await?;
                socket
            }
            None => self.connect().await?,
        };
        loop {
            // An answer to the waiting application that crossed with its start changes nothing: a
            // running application can't get other addresses.
            socket.recv().await?;
        }
    }

    /// Opens a connection and says what the application does.
    async fn connect(&self) -> Result<AppQueuesSocket, SessionsManagerClientError> {
        let mut socket = self
            .transport
            .app_queues(&self.scope, &self.replica_id)
            .await?;
        socket.send(&self.replica).await?;
        Ok(socket)
    }
}
