//! The workload companion's part in splitting the queues of its service.
//!
//! When the task definition declares queues that developers may split ([`SPLIT_QUEUES_ENV`]), the
//! bootstrap holds the application before `main`. The companion tells the sessions-manager which
//! queues the application reads and that it waits, and relays the addresses that come back to the
//! bootstrap, which sets them in the application's environment. It then says which addresses the
//! application got, over a connection that it keeps open, and opens again when it breaks, until
//! the task ends. That is how the resource manager knows which tasks still read a temporary
//! queue. With the sessions-manager that the operator hosts, which splits no queues of
//! serverless services, the companion asks nobody and only starts the application.
//!
//! An application that gets no answer in time starts with the queues of its task definition. It
//! then takes messages a developer's filter would have matched. The resource manager sees that from
//! what the companion says, and restarts the service, up to a limit.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ffi::OsStr,
    ops::Not,
    path::PathBuf,
    sync::{Arc, OnceLock},
    time::Duration,
};

use mirrord_remote_layer_protocol::{
    QUEUE_GATE_MARGIN, QUEUE_GATE_SOCKET_ENV, QUEUE_GATE_TIMEOUT, QueueGateAck, QueueGateMessage,
};
use mirrord_sessions_manager_client::{
    ALL_QUEUES, AppAddresses, AppPlatform, AppQueue, AppQueuesSocket, AppReplica, DirectTransport,
    QueueDeclaration, ReplicaId, ReplicaState, SPLIT_QUEUES_ENV, SPLIT_QUEUES_WHEN_ENV,
    ServiceScope, SessionsManagerClientError, SplitWhen,
};
use serde::{
    Deserialize,
    de::value::{Error as ValueError, StrDeserializer},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    time::{Instant, sleep, timeout_at},
};

use super::replica_id::resolve_app_platform;

/// How long the companion waits before it connects again, the first time and at most.
const RECONNECT_DELAY: Duration = Duration::from_millis(250);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(5);

/// How long the companion waits after a refusal that trying again soon won't change, such as from
/// a sessions-manager that is too old. It may be upgraded while the task runs.
const REFUSED_RECONNECT_DELAY: Duration = Duration::from_secs(5 * 60);

/// The queue addresses the application was started with in place of those of its task definition,
/// by environment variable. Unset until the queue gate started the application, and empty when
/// the application reads the queues of its task definition. It stays unset with the
/// sessions-manager that the operator hosts, and when the companion stops before it gets to the
/// gate. A session reads its environment with these, so that a local application reads the
/// queue that the deployed one does.
pub(crate) type StartedWith = Arc<OnceLock<HashMap<String, String>>>;

/// Whether [`SPLIT_QUEUES_WHEN_ENV`] of this task says that every declared queue is split always.
///
/// A value that is no [`SplitWhen`] leaves each queue with its own `split` key, and is logged.
fn every_queue_is_always_split() -> bool {
    let Some(value) = std::env::var(SPLIT_QUEUES_WHEN_ENV)
        .ok()
        .filter(|value| !value.is_empty())
    else {
        return false;
    };
    match SplitWhen::deserialize(StrDeserializer::<ValueError>::new(&value)) {
        Ok(SplitWhen::Always) => true,
        Ok(SplitWhen::OnSession) => false,
        Ok(SplitWhen::Unknown) | Err(_) => {
            tracing::warn!(
                "{SPLIT_QUEUES_WHEN_ENV} is neither `always` nor `on_session`, so each queue of \
                 {SPLIT_QUEUES_ENV} is split as its own `split` key says"
            );
            false
        }
    }
}

/// The queues of `declaration`, the value of [`SPLIT_QUEUES_ENV`], each with the value that its
/// variable has in the task definition, and split always when [`SPLIT_QUEUES_WHEN_ENV`] says so.
/// The companion inherits the application's environment, so it reads those values and that
/// variable from its own.
///
/// Leaves out what can't be used, and logs why.
fn declared_queues(declaration: &OsStr) -> Vec<AppQueue> {
    let entries =
        match serde_json::from_str::<Vec<serde_json::Value>>(&declaration.to_string_lossy()) {
            Ok(entries) => entries,
            Err(error) => {
                tracing::warn!(
                    %error,
                    "{SPLIT_QUEUES_ENV} is not a JSON array, so this service's queues can't be \
                     split"
                );
                return Vec::new();
            }
        };
    // Each entry by itself, so that one that can't be read leaves the others to split.
    let mut declarations = entries
        .into_iter()
        .enumerate()
        .filter_map(|(position, entry)| {
            let declaration = match serde_json::from_value::<QueueDeclaration>(entry) {
                Ok(declaration) => declaration,
                Err(error) => {
                    // Not the error itself, which may quote a value of the entry.
                    tracing::warn!(
                        category = ?error.classify(),
                        position,
                        "An entry of {SPLIT_QUEUES_ENV} doesn't have a readable `id`, `kind` and \
                         `env`, or another key of it has a value of the wrong type, so its queue \
                         can't be split"
                    );
                    return None;
                }
            };
            // A session asks for every queue with `*`, so no queue can have it as its id.
            if declaration.id.is_empty()
                || declaration.id == ALL_QUEUES
                || declaration.env.is_empty()
            {
                tracing::warn!(
                    position,
                    queue = declaration.id,
                    "An entry of {SPLIT_QUEUES_ENV} has an empty `id` or `env`, or the id \
                     `{ALL_QUEUES}`, so its queue can't be split"
                );
                return None;
            }
            Some(declaration)
        })
        .collect::<Vec<_>>();
    if every_queue_is_always_split() {
        for declaration in &mut declarations {
            declaration.split = SplitWhen::Always;
        }
    }

    let repeated = more_than_once(declarations.iter(), |declaration| &declaration.id);
    // A variable whose whole value is one address can move one queue. Several queues share a
    // variable only when each says where in its value its address is. Queues with a repeated id
    // are left out of both counts, since they are dropped anyway.
    let unique = declarations
        .iter()
        .filter(|declaration| !repeated.contains(&declaration.id))
        .collect::<Vec<_>>();
    let whole_value = unique
        .iter()
        .filter(|declaration| {
            declaration.value_selector.is_none() && declaration.value_pattern.is_none()
        })
        .map(|declaration| &declaration.env)
        .collect::<HashSet<_>>();
    let shared = more_than_once(unique.iter().copied(), |declaration| &declaration.env)
        .into_iter()
        .filter(|variable| whole_value.contains(variable))
        .collect::<HashSet<_>>();

    declarations
        .into_iter()
        .filter_map(|declaration| {
            if repeated.contains(&declaration.id) {
                tracing::warn!(
                    queue = declaration.id,
                    variable = declaration.env,
                    "{SPLIT_QUEUES_ENV} names two queues with one id, so neither can be split"
                );
                return None;
            }
            if shared.contains(&declaration.env) {
                tracing::warn!(
                    queue = declaration.id,
                    variable = declaration.env,
                    "{SPLIT_QUEUES_ENV} names more than one queue with this variable, and at least \
                     one of them without a `value_selector` or a `value_pattern` that says where \
                     its address is in the value, so none of them can be split"
                );
                return None;
            }
            match std::env::var(&declaration.env) {
                Ok(address) if !address.is_empty() => Some(AppQueue {
                    declaration,
                    address,
                }),
                _ => {
                    tracing::warn!(
                        queue = declaration.id,
                        variable = declaration.env,
                        "{SPLIT_QUEUES_ENV} names a variable that this task doesn't have, or that \
                         is empty, so the queue can't be split"
                    );
                    None
                }
            }
        })
        .collect()
}

/// The values under `key` that more than one of `declarations` has.
fn more_than_once<'a>(
    declarations: impl Iterator<Item = &'a QueueDeclaration>,
    key: fn(&QueueDeclaration) -> &String,
) -> HashSet<String> {
    let mut seen = HashSet::new();
    declarations
        .map(key)
        .filter(|value| !seen.insert(*value))
        .cloned()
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
            let Some(queue) = queues.iter().find(|queue| queue.declaration.id == *id) else {
                tracing::warn!(
                    queue = id,
                    "Ignoring the address of a queue that {SPLIT_QUEUES_ENV} doesn't declare"
                );
                return false;
            };
            match QueueGateMessage::set(&queue.declaration.env, address) {
                Some(message) => {
                    lines.push_str(&format!("{message}\n"));
                    true
                }
                None => {
                    tracing::warn!(
                        queue = id,
                        variable = queue.declaration.env,
                        "Ignoring a queue address that an environment variable can't hold: it \
                         has a line break or a NUL, or the variable's name is unusable"
                    );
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

    /// Writes `lines`, and waits until the bootstrap confirms them. It closes the socket instead
    /// when it starts the application without them.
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

/// Starts the application that the bootstrap holds with the queues of its task definition, for a
/// companion that fails before it can ask for others. Without it, the bootstrap would wait out
/// its timeout on every start of the application.
pub(crate) async fn start_unsplit() {
    if let Some(gate) = QueueGate::connect().await {
        gate.start(&[], BTreeMap::new()).await;
    }
}

/// Starts the application with the addresses the sessions-manager answers, and reports what it
/// reads until the task ends.
///
/// `declaration` is the value of [`SPLIT_QUEUES_ENV`]. `transport` is [`None`] for the
/// sessions-manager the operator hosts, which splits no queues of serverless services.
pub(crate) async fn run(
    scope: ServiceScope,
    replica_id: ReplicaId,
    declaration: &OsStr,
    transport: Option<DirectTransport>,
    started_with: StartedWith,
) {
    // Connected first, since the bootstrap waits for this connection.
    let gate = QueueGate::connect().await;
    let Some(transport) = transport else {
        tracing::warn!(
            "The sessions-manager that the mirrord operator hosts can't split the queues of a \
             serverless service, so {SPLIT_QUEUES_ENV} has no effect"
        );
        if let Some(gate) = gate {
            gate.start(&[], BTreeMap::new()).await;
        }
        return;
    };
    let mut companion = QueueCompanion {
        replica: AppReplica {
            // Looked up with the first connection.
            platform: AppPlatform::Unknown,
            queues: declared_queues(declaration),
            state: ReplicaState::Started {
                addresses: BTreeMap::new(),
            },
        },
        platform_resolved: false,
        scope,
        replica_id,
        transport,
    };

    let mut answered = None;
    if let Some(gate) = gate {
        // Without a usable queue there is nothing to ask for. The connection then only tells a
        // developer that this service has none.
        let addresses = if companion.replica.queues.is_empty() {
            BTreeMap::new()
        } else {
            companion.replica.state = ReplicaState::Waiting;
            match timeout_at(gate.deadline, companion.ask()).await {
                Ok(Ok((socket, answer))) => {
                    answered = Some(socket);
                    answer.addresses
                }
                Ok(Err(error)) => {
                    tracing::warn!(
                        %error,
                        "Failed to ask which queues to read, so the application starts with the \
                         queues of its task definition"
                    );
                    BTreeMap::new()
                }
                Err(_) => {
                    tracing::warn!(
                        "Nobody said which queues to read in time, so the application starts with \
                         the queues of its task definition"
                    );
                    BTreeMap::new()
                }
            }
        };
        let addresses = gate.start(&companion.replica.queues, addresses).await;
        tracing::info!(
            redirected_queues = ?addresses.keys().collect::<Vec<_>>(),
            "Started the application"
        );
        started_with.get_or_init(|| {
            companion
                .replica
                .queues
                .iter()
                .filter_map(|queue| {
                    let address = addresses.get(&queue.declaration.id)?;
                    Some((queue.declaration.env.clone(), address.clone()))
                })
                .collect()
        });
        companion.replica.state = ReplicaState::Started { addresses };
    }

    companion.report(answered).await
}

struct QueueCompanion {
    scope: ServiceScope,
    replica_id: ReplicaId,
    replica: AppReplica,
    /// Whether the platform's metadata answered for [`AppReplica::platform`], also when it says
    /// that no service runs this task. Until then, every connection asks it again.
    platform_resolved: bool,
    transport: DirectTransport,
}

impl QueueCompanion {
    /// Asks for the addresses of the waiting application, connecting again until they come, so
    /// the caller bounds the wait. Fails at once when trying again won't help.
    async fn ask(&mut self) -> Result<(AppQueuesSocket, AppAddresses), SessionsManagerClientError> {
        let mut delay = RECONNECT_DELAY;
        loop {
            let answered = async {
                let mut socket = self.connect().await?;
                let addresses = socket.recv().await?;
                Ok::<_, SessionsManagerClientError>((socket, addresses))
            };
            match answered.await {
                Err(error) if error.is_retryable() => {
                    tracing::debug!(%error, "Failed to ask for queue addresses, trying again");
                }
                answered => return answered,
            }
            sleep(delay).await;
            delay = (delay * 2).min(MAX_RECONNECT_DELAY);
        }
    }

    /// Keeps the sessions-manager informed about the started application, over `answered` as long
    /// as that connection lasts.
    async fn report(mut self, answered: Option<AppQueuesSocket>) {
        let mut open = match answered {
            // Without the platform the service can't be split, and a new connection looks it up
            // again.
            Some(_) if self.platform_resolved.not() => None,
            Some(mut socket) => socket.send(&self.replica).await.ok().map(|()| socket),
            None => None,
        };
        let mut delay = RECONNECT_DELAY;
        let mut failing = false;
        loop {
            let connected = match open.take() {
                Some(socket) => Ok(socket),
                None => self.connect().await,
            };
            let pause = match connected {
                Ok(mut socket) => {
                    failing = false;
                    let connected_at = Instant::now();
                    let error = loop {
                        // An answer to the waiting application that crossed with its start changes
                        // nothing: a running application can't get other addresses.
                        if let Err(error) = socket.recv().await {
                            break error;
                        }
                    };
                    tracing::debug!(%error, "Lost the queue splitting connection, reconnecting");
                    if connected_at.elapsed() > MAX_RECONNECT_DELAY {
                        delay = RECONNECT_DELAY;
                    }
                    delay
                }
                Err(error) => {
                    let pause = if error.is_retryable() {
                        delay
                    } else {
                        REFUSED_RECONNECT_DELAY
                    };
                    // Once for every time the connection is lost, not for every attempt.
                    if !failing {
                        tracing::warn!(
                            %error,
                            retry_in = ?pause,
                            "Failed to say which queues this service reads, so they can't be \
                             split until it works"
                        );
                    }
                    failing = true;
                    pause
                }
            };
            sleep(pause).await;
            delay = (delay * 2).min(MAX_RECONNECT_DELAY);
        }
    }

    /// Opens a connection and says what the application does.
    async fn connect(&mut self) -> Result<AppQueuesSocket, SessionsManagerClientError> {
        // A lookup that failed is tried again with each connection.
        if self.platform_resolved.not()
            && let Some(platform) = resolve_app_platform().await
        {
            self.replica.platform = platform;
            self.platform_resolved = true;
        }
        let mut socket = self
            .transport
            .app_queues(&self.scope, &self.replica_id)
            .await?;
        socket.send(&self.replica).await?;
        Ok(socket)
    }
}
