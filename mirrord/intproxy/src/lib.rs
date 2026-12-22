#![warn(clippy::indexing_slicing)]
#![deny(unused_crate_dependencies)]

use std::{
    collections::{HashMap, HashSet, VecDeque},
    ops::ControlFlow,
    time::{Duration, Instant},
};

use background_tasks::{BackgroundTasks, TaskSender, TaskUpdate};
use error::UnexpectedAgentMessage;
use futures::FutureExt;
use layer_conn::LayerConnection;
use layer_initializer::{LayerInitializer, LayerInitializerShutdown};
use main_tasks::{FromLayer, LayerForked, MainTaskId, NewLayer, ProxyMessage, ToLayer};
use mirrord_config::{
    experimental::ExperimentalConfig, feature::network::incoming::tls_delivery::LocalTlsDelivery,
};
use mirrord_intproxy_protocol::{
    IncomingRequest, LayerId, LayerToProxyMessage, LocalMessage, MessageId, ProcessInfo,
};
use mirrord_protocol::{
    CLIENT_READY_FOR_LOGS, ClientMessage, DaemonMessage, FileRequest, LogLevel,
};
use mirrord_protocol_io::{Client, TxHandle};
use ping_pong::{PingPong, PingPongMessage};
use proxies::{
    files::{FilesProxy, FilesProxyMessage},
    incoming::{IncomingProxy, IncomingProxyMessage, tls::LocalTlsSetup},
    outgoing::{OutgoingProxy, OutgoingProxyMessage},
    simple::{SimpleProxy, SimpleProxyMessage},
};
use semver::Version;
use tokio::{
    net::TcpListener,
    time,
    time::{Interval, MissedTickBehavior},
};
use tokio_util::sync::CancellationToken;
// Suppressors for `unused_crate_dependencies` on the `lib test` build. These dev-deps are
// referenced only from the integration test in `tests/session_monitor_round_trip.rs`, which
// is a separate compilation unit, so the lib-test target sees them as unused without these.
#[cfg(test)]
use {mirrord_session_monitor_client as _, tempfile as _};

use crate::{
    agent_conn::{AgentConnection, AgentConnectionMessage},
    background_tasks::{RestartableBackgroundTaskWrapper, TaskError},
    error::{ProxyRuntimeError, ProxyStartupError},
    failover_strategy::FailoverStrategy,
    main_tasks::{ConnectionRefresh, LayerClosed},
    session_monitor::{MonitorEvent, MonitorTx, RedactedVarNames, chaos::ChaosWatcherRx},
    timings::{CallTimingsRecorder, IncomingRequestTimings, WRITE_INTERVAL, take_queued_snapshots},
};

pub mod agent_conn;
pub mod background_tasks;
pub mod error;
mod failover_strategy;
mod layer_conn;
mod layer_initializer;
pub mod main_tasks;
pub mod ping_pong;
mod process_termination;
pub mod proxies;
mod remote_resources;
mod request_queue;
pub mod session_monitor;
pub mod sidecar_protocol;
pub mod timings;

/// Extracts the primary file path from a [`FileRequest`] variant, if one exists.
///
/// Use `Variant => field` for required path fields and `Variant =>? field` for optional ones.
macro_rules! file_request_path_of {
    ($req:expr, $($Variant:ident => $field:ident),+ $(,)?) => {
        match $req {
            $(FileRequest::$Variant(r) => Some(r.$field.to_string_lossy().into_owned()),)+
            _ => None,
        }
    };
    ($req:expr, $($Variant:ident => $field:ident),+ , @opt $($OptVariant:ident => $opt_field:ident),+ $(,)?) => {
        match $req {
            $(FileRequest::$Variant(r) => Some(r.$field.to_string_lossy().into_owned()),)+
            $(FileRequest::$OptVariant(r) => r.$opt_field.as_ref().map(|p| p.to_string_lossy().into_owned()),)+
            _ => None,
        }
    };
}

fn file_request_path(req: &FileRequest) -> Option<String> {
    file_request_path_of!(req,
        Open => path,
        OpenRelative => path,
        Access => pathname,
        ReadLink => path,
        MakeDir => pathname,
        MakeDirAt => pathname,
        RemoveDir => pathname,
        Unlink => pathname,
        UnlinkAt => pathname,
        StatFs => path,
        StatFsV2 => path,
        Rename => old_path,
        @opt Xstat => path,
    )
}

/// [`TaskSender`]s for main background tasks. See [`MainTaskId`].
pub(crate) struct LayerInitializerTask {
    _sender: TaskSender<LayerInitializer>,
    shutdown: LayerInitializerShutdown,
    finished: bool,
}

struct TaskTxs {
    layers: HashMap<LayerId, TaskSender<LayerConnection>>,
    layer_initializer: LayerInitializerTask,
    agent: TaskSender<RestartableBackgroundTaskWrapper<AgentConnection>>,
    simple: TaskSender<SimpleProxy>,
    ping_pong: TaskSender<RestartableBackgroundTaskWrapper<PingPong>>,
    outgoing: TaskSender<OutgoingProxy>,
    incoming: TaskSender<IncomingProxy>,
    files: TaskSender<FilesProxy>,
}

/// This struct contains logic for proxying between multiple layer instances and one agent.
/// It maintains a singe agent connection.
///
/// Utilizes multiple [`BackgroundTask`](background_tasks::BackgroundTask)s to split logic of
/// different mirrod features (e.g. file operations and incoming traffic).
pub struct IntProxy {
    any_connection_accepted: bool,
    background_tasks: BackgroundTasks<MainTaskId, ProxyMessage, ProxyRuntimeError>,
    task_txs: TaskTxs,

    /// this set holds the ids of current layer and msg involved in an exchange with proxy
    pending_layers: HashSet<(LayerId, MessageId)>,

    /// [`mirrord_protocol`] version negotiated with the agent.
    protocol_version: Option<Version>,

    /// Temporary message queue for any [`ProxyMessage`] from layer or to agent that are sent
    /// during reconnection state.
    reconnect_task_queue: Option<VecDeque<ProxyMessage>>,

    // Simple ping preset state-machine to debounce ping-pong resets (from agent activity) to at
    // most every 10/th of `PING_INTERVAL`
    ping_pong_update_debounce: Interval,
    ping_pong_update_allowed: bool,

    /// Connected layer process information for periodic logging
    connected_layers: HashMap<LayerId, ProcessInfo>,

    /// Interval for logging connected process information
    process_logging_interval: Interval,

    /// Send handle for the agent connection
    agent_tx: TxHandle<Client>,

    /// Session monitor event sender
    monitor_tx: MonitorTx,

    /// Keeps the session's call timings and writes them to a file. [`None`] when nobody asked
    /// for the file, in which case the layers' snapshots are dropped.
    call_timings: Option<CallTimingsRecorder>,

    /// When to hand the call timings out for writing if they changed.
    call_timings_tick: Interval,

    /// The tally the incoming proxy's HTTP clients count their requests in. The incoming proxy
    /// is built before anyone can ask for a summary, so the tally always exists and stays off
    /// until [`Self::with_call_timings`].
    incoming_request_timings: IncomingRequestTimings,
}

/// Timing configuration for [`IntProxy`] maintenance tasks.
pub struct IntProxyIntervals {
    pub ping: Duration,
    pub process_logging: Duration,
}

pub(crate) struct ShutdownLayers {
    /// Layer IDs distinguish a new registration from an older layer whose PID was reused.
    pub(crate) layer_pids: HashMap<LayerId, i32>,
    pub(crate) error: Option<ProxyStartupError>,
    accepted_layers: Vec<NewLayer>,
}

impl ShutdownLayers {
    /// Keeps the connection of `layer` open until its process is terminated.
    fn add(&mut self, layer: NewLayer) {
        self.layer_pids.insert(layer.id, layer.process_info.pid);
        self.accepted_layers.push(layer);
    }

    pub(crate) fn pids(&self) -> HashSet<i32> {
        self.layer_pids.values().copied().collect()
    }
}

fn collect_shutdown_update(
    update: (MainTaskId, TaskUpdate<ProxyMessage, ProxyRuntimeError>),
    shutdown_layers: &mut ShutdownLayers,
) -> bool {
    match update {
        (_, TaskUpdate::Message(ProxyMessage::NewLayer(layer))) => {
            shutdown_layers.add(layer);
            false
        }
        (MainTaskId::LayerConnection(layer_id), TaskUpdate::Finished(_)) => {
            shutdown_layers.layer_pids.remove(&layer_id);
            false
        }
        (MainTaskId::LayerInitializer, TaskUpdate::Finished(result)) => {
            tracing::trace!(
                ?result,
                "Layer initializer finished while acceptance was quiescing"
            );
            if let Err(error) = result {
                shutdown_layers.error = Some(ProxyStartupError::LayerInitializerQuiescing(
                    Box::new(error),
                ));
            }
            true
        }
        (task_id, TaskUpdate::Finished(result)) => {
            tracing::trace!(%task_id, ?result, "Task finished while layer acceptance was quiescing");
            false
        }
        (_, TaskUpdate::Message(_)) => false,
    }
}

/// Stops layer acceptance and returns only after every accepted registration has crossed into the
/// owner's layer set. Completed connections are removed before their PIDs can be signalled.
///
/// The initializer acknowledgement is independent of its bounded output channel, while this
/// routine keeps draining that channel. Once acknowledged, one final nonblocking drain captures
/// sends that completed immediately before the acknowledgement.
pub(crate) async fn quiesce_and_collect_layers(
    background_tasks: &mut BackgroundTasks<MainTaskId, ProxyMessage, ProxyRuntimeError>,
    layer_initializer: &mut LayerInitializerTask,
    connected_layers: &HashMap<LayerId, ProcessInfo>,
) -> ShutdownLayers {
    let mut shutdown_layers = ShutdownLayers {
        layer_pids: connected_layers
            .iter()
            .map(|(id, info)| (*id, info.pid))
            .collect(),
        error: None,
        accepted_layers: Vec::new(),
    };
    let mut tasks_open = true;
    let mut initializer_finished = layer_initializer.finished;
    let mut quiesced = None;

    layer_initializer.shutdown.cancellation.cancel();
    background_tasks.resume_messages(MainTaskId::LayerInitializer);

    while quiesced.is_none() || !initializer_finished {
        tokio::select! {
            biased;
            result = &mut layer_initializer.shutdown.quiesced, if quiesced.is_none() => {
                quiesced = Some(result);
            }
            update = background_tasks.next(), if tasks_open && !initializer_finished => {
                match update {
                    Some(update) => {
                        initializer_finished = collect_shutdown_update(update, &mut shutdown_layers);
                        layer_initializer.finished |= initializer_finished;
                    }
                    None => {
                        tasks_open = false;
                        initializer_finished = true;
                    }
                }
            }
        }
    }

    while let Some(Some(update)) = background_tasks.next().now_or_never() {
        layer_initializer.finished |= collect_shutdown_update(update, &mut shutdown_layers);
    }

    if matches!(quiesced, Some(Err(_))) && shutdown_layers.error.is_none() {
        shutdown_layers.error = Some(ProxyStartupError::LayerInitializerQuiescenceClosed);
    }

    shutdown_layers
}

/// Ends the proxy once it has gone without layer connections for too long, however busy its
/// other tasks are.
pub(crate) struct IdleTimeout {
    first_timeout: Duration,
    idle_timeout: Duration,
    idle_since: Option<time::Instant>,
}

impl IdleTimeout {
    pub(crate) fn new(first_timeout: Duration, idle_timeout: Duration) -> Self {
        Self {
            first_timeout,
            idle_timeout,
            idle_since: Some(time::Instant::now()),
        }
    }

    /// Restarts the countdown when the last layer connection closes.
    pub(crate) fn observe(&mut self, has_layer_connections: bool) {
        if has_layer_connections {
            self.idle_since = None;
        } else {
            self.idle_since.get_or_insert_with(time::Instant::now);
        }
    }

    /// Resolves when the countdown runs out, with an error if no layer ever connected.
    ///
    /// A timeout too large to represent never runs out.
    pub(crate) async fn expired(
        &self,
        any_connection_accepted: bool,
    ) -> Result<(), ProxyStartupError> {
        let timeout = if any_connection_accepted {
            self.idle_timeout
        } else {
            self.first_timeout
        };

        let Some(deadline) = self
            .idle_since
            .and_then(|idle_since| idle_since.checked_add(timeout))
        else {
            return std::future::pending().await;
        };

        time::sleep_until(deadline).await;

        if !any_connection_accepted {
            return Err(ProxyStartupError::ConnectionAcceptTimeout);
        }

        tracing::info!("Reached the idle timeout with no active layer connections");

        Ok(())
    }
}

impl IntProxy {
    /// Size of channels used to communicate with main tasks (see [`MainTaskId`]).
    const CHANNEL_SIZE: usize = 512;
    /// Default test interval for checking whether the agent connection is still alive.
    #[cfg(test)]
    const PING_INTERVAL: Duration = Duration::from_secs(1);
    /// How many sequential reconnects should PingPong task attepmt to perform before giving up.
    const PING_PONG_MAX_RECONNECTS: usize = 5;

    /// Creates a new [`IntProxy`] using existing [`AgentConnection`].
    /// The returned instance will accept connections from the layers using the given
    /// [`TcpListener`].
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_connection(
        agent_conn: AgentConnection,
        listener: TcpListener,
        file_buffer_size: u64,
        https_delivery: LocalTlsDelivery,
        intervals: IntProxyIntervals,
        experimental: &ExperimentalConfig,
        monitor_tx: MonitorTx,
        chaos_rx: ChaosWatcherRx,
    ) -> Self {
        let mut background_tasks: BackgroundTasks<MainTaskId, ProxyMessage, ProxyRuntimeError> =
            BackgroundTasks::new(agent_conn.connection.tx_handle());

        let incoming_request_timings = IncomingRequestTimings::default();

        let (layer_initializer, layer_initializer_shutdown) = LayerInitializer::new(listener);
        let layer_initializer = background_tasks.register(
            layer_initializer,
            MainTaskId::LayerInitializer,
            Self::CHANNEL_SIZE,
        );

        let agent_conn_reconnectable = agent_conn.reconnectable();

        // We need to negotiate mirrord-protocol version
        // before we can process layers' requests.
        //
        // If we don't do this, we risk responding with `NotImplemented`
        // to requests that have a requirement on the mirrord-protocol version.
        background_tasks.suspend_messages(MainTaskId::LayerInitializer);
        let ping_pong = background_tasks.register_restartable(
            PingPong::new(
                intervals.ping,
                if agent_conn_reconnectable {
                    Self::PING_PONG_MAX_RECONNECTS
                } else {
                    0
                },
            ),
            MainTaskId::PingPong,
            Self::CHANNEL_SIZE,
        );
        let simple = background_tasks.register(
            SimpleProxy::new(),
            MainTaskId::SimpleProxy,
            Self::CHANNEL_SIZE,
        );
        let outgoing = background_tasks.register(
            OutgoingProxy::new(
                experimental.non_blocking_tcp_connect,
                experimental.latency.receive_delay,
                experimental.latency.transmit_delay,
                chaos_rx.clone(),
                monitor_tx.clone(),
            ),
            MainTaskId::OutgoingProxy,
            Self::CHANNEL_SIZE,
        );
        let incoming = background_tasks.register(
            IncomingProxy::new(
                Duration::from_millis(experimental.idle_local_http_connection_timeout),
                LocalTlsSetup::from_config(https_delivery),
                monitor_tx.clone(),
            )
            .with_request_timings(incoming_request_timings.clone()),
            MainTaskId::IncomingProxy,
            Self::CHANNEL_SIZE,
        );
        let files = background_tasks.register(
            FilesProxy::new(file_buffer_size),
            MainTaskId::FilesProxy,
            Self::CHANNEL_SIZE,
        );

        let agent_tx = agent_conn.connection.tx_handle();

        let agent = background_tasks.register_restartable(
            agent_conn,
            MainTaskId::AgentConnection,
            Self::CHANNEL_SIZE,
        );

        let mut ping_pong_update_debounce = time::interval(intervals.ping / 10);
        ping_pong_update_debounce.set_missed_tick_behavior(MissedTickBehavior::Delay);

        let mut process_logging_interval = time::interval(intervals.process_logging);
        process_logging_interval.set_missed_tick_behavior(MissedTickBehavior::Delay);

        // A proxy busy with traffic may miss ticks; the next one still writes the newest numbers,
        // so there is nothing to catch up on.
        let mut call_timings_tick = time::interval(WRITE_INTERVAL);
        call_timings_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

        Self {
            any_connection_accepted: false,
            background_tasks,
            task_txs: TaskTxs {
                layers: Default::default(),
                layer_initializer: LayerInitializerTask {
                    _sender: layer_initializer,
                    shutdown: layer_initializer_shutdown,
                    finished: false,
                },
                agent,
                simple,
                outgoing,
                incoming,
                ping_pong,
                files,
            },
            pending_layers: Default::default(),
            protocol_version: None,
            reconnect_task_queue: Default::default(),
            ping_pong_update_debounce,
            ping_pong_update_allowed: false,
            connected_layers: HashMap::new(),
            process_logging_interval,
            agent_tx,
            monitor_tx,
            call_timings: None,
            call_timings_tick,
            incoming_request_timings,
        }
    }

    /// Makes the proxy keep the session's call timings in `recorder`'s file.
    pub fn with_call_timings(mut self, mut recorder: CallTimingsRecorder) -> Self {
        self.incoming_request_timings.enable();
        recorder
            .timings()
            .count_incoming_requests(self.incoming_request_timings.clone());
        self.call_timings = Some(recorder);
        self
    }

    /// Check if any layer connections are still alive
    fn has_layer_connections(&self) -> bool {
        !self.task_txs.layers.is_empty()
    }

    /// Check if any layer is waiting for the agent reconnect to finish before it registers.
    fn has_queued_layers(&self) -> bool {
        self.reconnect_task_queue
            .iter()
            .flatten()
            .any(|message| matches!(message, ProxyMessage::NewLayer(_)))
    }

    /// Runs the main event loop till a failure or success happens, if the failure is manageable, it
    /// goes in failover state starting to update every layer with the error content on every new or
    /// pending task. In failover state it continues to accept connection from layers
    /// Expects to accept the first layer connection within the given `first_timeout`.
    /// Exits after `idle_timeout` when there are no more layer connections.
    pub async fn run(
        self,
        first_timeout: Duration,
        idle_timeout: Duration,
    ) -> Result<(), ProxyStartupError> {
        self.run_with_shutdown(first_timeout, idle_timeout, CancellationToken::new())
            .await
    }

    /// Runs the proxy until its normal exit conditions are met or `shutdown` is cancelled.
    ///
    /// Cancellation terminates every process with a currently registered layer before dropping
    /// the layer connections. This prevents idle injected processes from surviving solely because
    /// they have not made another hooked call that would observe the closed connection.
    pub async fn run_with_shutdown(
        self,
        first_timeout: Duration,
        idle_timeout: Duration,
        shutdown: CancellationToken,
    ) -> Result<(), ProxyStartupError> {
        match self.run_inner(first_timeout, idle_timeout, &shutdown).await {
            ControlFlow::Break(result) => result,
            ControlFlow::Continue(failover_strategy) => {
                failover_strategy
                    .run(idle_timeout, idle_timeout, &shutdown)
                    .await
            }
        }
    }

    /// Runs the main event loop of this proxy.
    ///
    /// Fails if the first layer connection is not accepted within the given `first_timeout`.
    /// Exits after `idle_timeout` when there are no more layer connections.
    ///
    /// # Returns
    ///
    /// 1. [`ControlFlow::Continue`] if a critical error was encountered. The [`FailoverStrategy`]
    ///    can be run in order to handle pending and future layer requests.
    /// 2. [`ControlFlow::Break`] if the proxy exited normally, or no layer connection was accepted
    ///    within the given `first_timeout`.
    async fn run_inner(
        self,
        first_timeout: Duration,
        idle_timeout: Duration,
        shutdown: &CancellationToken,
    ) -> ControlFlow<Result<(), ProxyStartupError>, FailoverStrategy> {
        self.agent_tx
            .send(ClientMessage::SwitchProtocolVersion(
                mirrord_protocol::VERSION.clone(),
            ))
            .await;

        let mut proxy = self;
        let mut idle = IdleTimeout::new(first_timeout, idle_timeout);

        // A natural timeout can race with a decoded registration just as SIGTERM can. Every exit
        // must stop acceptance and drain that registration before dropping the layer connection.
        let exit_result: Option<Result<(), ProxyStartupError>> = loop {
            idle.observe(proxy.has_layer_connections() || proxy.has_queued_layers());

            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break None,

                Some((task_id, task_update)) = proxy.background_tasks.next() => {
                    tracing::trace!(
                        %task_id,
                        ?task_update,
                        "Received a task update",
                    );
                    if task_id == MainTaskId::LayerInitializer
                        && matches!(&task_update, TaskUpdate::Finished(_))
                    {
                        proxy.task_txs.layer_initializer.finished = true;
                    }
                    if let Err(error) = proxy.handle_task_update(task_id, task_update).await {
                        tracing::error!(%error, "Proxy encountered a critical error, and is entering the failover state...");
                        return ControlFlow::Continue(FailoverStrategy::from_failed_proxy(proxy, error));
                    }
                }

                _ = proxy.ping_pong_update_debounce.tick(), if proxy.has_layer_connections() => {
                    proxy.ping_pong_update_allowed = true;
                }

                _ = proxy.process_logging_interval.tick() => {
                    // Always log this, even if there are no connected layers.
                    // This way we can be sure that intproxy's Tokio runtime is making progress.
                    tracing::info!(
                        count = proxy.connected_layers.len(),
                        layers = ?proxy.connected_layers,
                        "State of connected layers",
                    );
                }

                _ = proxy.call_timings_tick.tick(), if proxy.call_timings.is_some() => {
                    if let Some(recorder) = &mut proxy.call_timings {
                        recorder.publish_if_changed();
                    }
                }

                result = idle.expired(proxy.any_connection_accepted) => break Some(result),
            }
        };

        let mut shutdown_layers = quiesce_and_collect_layers(
            &mut proxy.background_tasks,
            &mut proxy.task_txs.layer_initializer,
            &proxy.connected_layers,
        )
        .await;
        // The layer initializer acknowledged these registrations, so their processes run with
        // mirrord even though the proxy held them back for a reconnect.
        for message in proxy.reconnect_task_queue.take().into_iter().flatten() {
            if let ProxyMessage::NewLayer(layer) = message {
                shutdown_layers.add(layer);
            }
        }
        tracing::info!(
            pids = ?shutdown_layers.pids(),
            "Proxy exiting. Terminating registered processes before closing their layer connections.",
        );
        let termination_error = process_termination::terminate_processes(shutdown_layers.pids())
            .await
            .err();
        let shutdown_error = shutdown_layers.error.take();
        std::mem::drop(shutdown_layers);

        std::mem::drop(proxy.task_txs);

        if let Some(recorder) = proxy.call_timings.take() {
            recorder.finish().await;
        }

        tracing::info!("Collecting background task results before exiting");
        let results = proxy.background_tasks.results().await;

        for (task_id, result) in results {
            tracing::trace!(
                %task_id,
                ?result,
                "Collected a background task result",
            );
        }

        ControlFlow::Break(match exit_result {
            Some(Err(error)) => Err(error),
            _ => match shutdown_error {
                Some(error) => Err(error),
                None => termination_error.map_or(Ok(()), |error| {
                    Err(ProxyStartupError::ProcessTermination(error.0))
                }),
            },
        })
    }

    /// Routes a [`ProxyMessage`] to the correct background task.
    /// [`ProxyMessage::NewLayer`] is handled here, as an exception.
    async fn handle(&mut self, msg: ProxyMessage) -> Result<(), ProxyRuntimeError> {
        match msg {
            ProxyMessage::NewLayer(_) | ProxyMessage::FromLayer(_)
                if self.reconnect_task_queue.is_some() =>
            {
                // We are in reconnect state so should queue this message.
                self.reconnect_task_queue
                    .as_mut()
                    .unwrap_or_else(|| {
                        tracing::error!("Unexpected state: reconnect_task_queue should contain a value when the proxy is in reconnect state");
                        panic!("reconnect_task_queue should contain value when in reconnect state")
                    })
                    .push_back(msg);
            }
            ProxyMessage::NewLayer(new_layer) => {
                self.any_connection_accepted = true;

                self.monitor_tx.emit(MonitorEvent::LayerConnected {
                    pid: new_layer.process_info.pid as u32,
                    parent_pid: u32::try_from(new_layer.process_info.parent_pid)
                        .ok()
                        .filter(|parent_pid| *parent_pid > 0),
                    process_name: new_layer.process_info.name.clone(),
                    cmdline: new_layer.process_info.cmdline.clone(),
                });
                self.connected_layers
                    .insert(new_layer.id, new_layer.process_info);
                // The session's file exists from the moment its application starts, before the
                // first numbers arrive, so the command can tell "no calls yet" from "no session".
                if let Some(recorder) = &mut self.call_timings {
                    recorder.publish();
                }
                let tx = self.background_tasks.register(
                    LayerConnection::new(new_layer.stream, new_layer.id),
                    MainTaskId::LayerConnection(new_layer.id),
                    Self::CHANNEL_SIZE,
                );
                self.task_txs.layers.insert(new_layer.id, tx);

                if let Some(parent) = new_layer.parent_id {
                    let msg = LayerForked {
                        child: new_layer.id,
                        parent,
                    };

                    self.task_txs
                        .files
                        .send(FilesProxyMessage::LayerForked(msg))
                        .await;
                    self.task_txs
                        .incoming
                        .send(IncomingProxyMessage::LayerForked(msg))
                        .await;
                    self.task_txs
                        .outgoing
                        .send(OutgoingProxyMessage::LayerForked(msg))
                        .await;
                }
            }
            ProxyMessage::FromAgent(msg) => self.handle_agent_message(msg).await?,
            ProxyMessage::FromLayer(msg) => {
                if !matches!(
                    msg.message,
                    LayerToProxyMessage::Incoming(IncomingRequest::PortUnsubscribe(_))
                        | LayerToProxyMessage::CallTimings(_)
                ) {
                    self.pending_layers.insert((msg.layer_id, msg.message_id));
                }
                self.handle_layer_message(msg).await?
            }
            ProxyMessage::ToLayer(msg) => {
                let ToLayer {
                    message,
                    message_id,
                    layer_id,
                } = msg;
                self.pending_layers.remove(&(layer_id, message_id));
                if let Some(recorder) = &mut self.call_timings {
                    recorder.timings().layer_response(
                        layer_id,
                        message_id,
                        &message,
                        Instant::now(),
                    );
                }
                if let Some(tx) = self.task_txs.layers.get(&layer_id) {
                    tx.send(LocalMessage {
                        message_id,
                        inner: message,
                    })
                    .await;
                }
            }
            ProxyMessage::ConnectionRefresh(kind) => self.handle_connection_refresh(kind).await?,
        }

        Ok(())
    }

    /// Handles a [`TaskUpdate`] from one of the main tasks (see [`MainTaskId`]).
    async fn handle_task_update(
        &mut self,
        task_id: MainTaskId,
        update: TaskUpdate<ProxyMessage, ProxyRuntimeError>,
    ) -> Result<(), ProxyRuntimeError> {
        match (task_id, update) {
            (MainTaskId::LayerConnection(LayerId(id)), TaskUpdate::Finished(result)) => {
                match result {
                    Ok(()) => {
                        tracing::info!(layer_id = id, "Layer connection closed");
                    }
                    Err(error) => {
                        tracing::error!(layer_id = id, %error, "Layer connection failed");
                    }
                }

                if let Some(info) = self.connected_layers.get(&LayerId(id)) {
                    self.monitor_tx.emit(MonitorEvent::LayerDisconnected {
                        pid: info.pid as u32,
                    });
                }

                let msg = LayerClosed { id: LayerId(id) };

                self.task_txs
                    .files
                    .send(FilesProxyMessage::LayerClosed(msg))
                    .await;
                self.task_txs
                    .incoming
                    .send(IncomingProxyMessage::LayerClosed(msg))
                    .await;
                self.task_txs
                    .outgoing
                    .send(OutgoingProxyMessage::LayerClosed(msg))
                    .await;

                self.task_txs.layers.remove(&LayerId(id));
                self.connected_layers.remove(&LayerId(id));
                self.pending_layers.retain(|(layer_id, _)| layer_id.0 != id);
                if let Some(recorder) = &mut self.call_timings {
                    // A snapshot the layer sent during a reconnect is its last word, so it
                    // counts now and does not stay behind to be replayed after the close.
                    let queued = self
                        .reconnect_task_queue
                        .as_mut()
                        .and_then(|queue| take_queued_snapshots(queue, LayerId(id)));
                    if let Some(snapshot) = queued {
                        recorder.timings().layer_snapshot(LayerId(id), snapshot);
                    }
                    recorder.timings().layer_closed(LayerId(id));
                    recorder.publish_now();
                }
            }

            (task_id, TaskUpdate::Finished(res)) => match res {
                Ok(()) => {
                    tracing::error!(%task_id, "One of the main tasks finished unexpectedly");
                    Err(ProxyRuntimeError::TaskExit(task_id))?;
                }
                Err(TaskError::Error(error)) => {
                    tracing::error!(%task_id, %error, "One of the main tasks failed");
                    Err(error)?;
                }
                Err(TaskError::Panic) => {
                    tracing::error!(%task_id, "One of the main tasks panicked");
                    Err(ProxyRuntimeError::TaskPanic(task_id))?;
                }
            },

            (_, TaskUpdate::Message(msg)) => self.handle(msg).await?,
        }

        Ok(())
    }

    /// Routes most messages from the agent to the correct background task.
    ///
    /// Some messages are handled here.
    async fn handle_agent_message(
        &mut self,
        message: DaemonMessage,
    ) -> Result<(), ProxyRuntimeError> {
        if self.ping_pong_update_allowed
            && !matches!(message, DaemonMessage::Pong | DaemonMessage::Close(_))
        {
            self.task_txs
                .ping_pong
                .send(PingPongMessage::AgentSentMessage)
                .await;
            self.ping_pong_update_allowed = false;
        }

        match message {
            DaemonMessage::Pong => {
                self.task_txs
                    .ping_pong
                    .send(PingPongMessage::AgentSentPong)
                    .await
            }
            DaemonMessage::OperatorPing(id) => {
                self.agent_tx.send(ClientMessage::OperatorPong(id)).await
            }
            DaemonMessage::Close(reason) => Err(ProxyRuntimeError::AgentFailed(reason))?,
            DaemonMessage::TcpOutgoing(msg) => {
                self.task_txs
                    .outgoing
                    .send(OutgoingProxyMessage::AgentStream(msg))
                    .await
            }
            DaemonMessage::UdpOutgoing(msg) => {
                self.task_txs
                    .outgoing
                    .send(OutgoingProxyMessage::AgentDatagrams(msg))
                    .await
            }
            DaemonMessage::SeqpacketOutgoing(msg) => {
                self.task_txs
                    .outgoing
                    .send(OutgoingProxyMessage::AgentSeqpacket(msg))
                    .await
            }
            DaemonMessage::File(msg) => {
                self.task_txs
                    .files
                    .send(FilesProxyMessage::FileRes(msg))
                    .await
            }
            DaemonMessage::GetAddrInfoResponse(msg) => {
                self.task_txs
                    .simple
                    .send(SimpleProxyMessage::AddrInfoRes(msg))
                    .await
            }
            DaemonMessage::Tcp(msg) => {
                self.task_txs
                    .incoming
                    .send(IncomingProxyMessage::AgentMirror(msg))
                    .await
            }
            DaemonMessage::TcpSteal(msg) => {
                self.task_txs
                    .incoming
                    .send(IncomingProxyMessage::AgentSteal(msg))
                    .await
            }
            DaemonMessage::SwitchProtocolVersionResponse(protocol_version) => {
                let previous = self.protocol_version.replace(protocol_version.clone());
                if previous.is_none() {
                    // We can now process layers' requests.
                    self.background_tasks
                        .resume_messages(MainTaskId::LayerInitializer);
                }

                if CLIENT_READY_FOR_LOGS.matches(&protocol_version) {
                    self.agent_tx.send(ClientMessage::ReadyForLogs).await;
                }

                self.task_txs
                    .files
                    .send(FilesProxyMessage::ProtocolVersion(protocol_version.clone()))
                    .await;

                self.task_txs
                    .simple
                    .send(SimpleProxyMessage::ProtocolVersion(
                        protocol_version.clone(),
                    ))
                    .await;

                self.task_txs
                    .incoming
                    .send(IncomingProxyMessage::AgentProtocolVersion(
                        protocol_version.clone(),
                    ))
                    .await;

                self.task_txs
                    .outgoing
                    .send(OutgoingProxyMessage::AgentProtocolVersion(protocol_version))
                    .await;

                if let Some(task_queue) = self.reconnect_task_queue.take() {
                    Box::pin(async {
                        for msg in task_queue {
                            tracing::debug!(?msg, "dequeueing message for reconnect");

                            self.handle(msg).await?;
                        }

                        Ok::<(), ProxyRuntimeError>(())
                    })
                    .await?;
                };
            }
            DaemonMessage::LogMessage(log) => match log.level {
                LogLevel::Error => tracing::error!(
                    message = log.message,
                    "Received a log message from the agent"
                ),
                LogLevel::Warn => tracing::warn!(
                    message = log.message,
                    "Received a log message from the agent"
                ),
                LogLevel::Info => tracing::info!(
                    message = log.message,
                    "Received a log message from the agent"
                ),
            },
            DaemonMessage::GetEnvVarsResponse(res) => {
                self.task_txs
                    .simple
                    .send(SimpleProxyMessage::GetEnvRes(res.map(Into::into)))
                    .await
            }
            message @ DaemonMessage::PauseTarget(_)
            | message @ DaemonMessage::Vpn(_)
            | message @ DaemonMessage::ReverseDnsLookup(_) => {
                Err(ProxyRuntimeError::UnexpectedAgentMessage(
                    UnexpectedAgentMessage(message.into()),
                ))?;
            }
        }

        Ok(())
    }

    /// Routes a message from the layer to the correct background task.
    async fn handle_layer_message(&mut self, message: FromLayer) -> Result<(), ProxyRuntimeError> {
        let FromLayer {
            message_id,
            layer_id,
            message,
        } = message;

        if let Some(recorder) = &mut self.call_timings {
            recorder
                .timings()
                .layer_request(layer_id, message_id, &message, Instant::now());
        }

        match message {
            LayerToProxyMessage::File(req) => {
                self.monitor_tx.emit(MonitorEvent::FileOp {
                    path: file_request_path(&req),
                    operation: <&str>::from(&req).to_owned(),
                });
                self.task_txs
                    .files
                    .send(FilesProxyMessage::FileReq(message_id, layer_id, req))
                    .await;
            }
            LayerToProxyMessage::GetAddrInfo(req) => {
                self.monitor_tx.emit(MonitorEvent::DnsQuery {
                    host: req.node.clone(),
                });
                self.task_txs
                    .simple
                    .send(SimpleProxyMessage::AddrInfoReq(message_id, layer_id, req))
                    .await
            }
            LayerToProxyMessage::Outgoing(req) => {
                self.task_txs
                    .outgoing
                    .send(OutgoingProxyMessage::Layer(req, message_id, layer_id))
                    .await
            }
            LayerToProxyMessage::Incoming(req) => {
                self.task_txs
                    .incoming
                    .send(IncomingProxyMessage::LayerRequest(
                        message_id, layer_id, req,
                    ))
                    .await
            }
            LayerToProxyMessage::GetEnv(req) => {
                self.monitor_tx.emit(MonitorEvent::EnvVar {
                    vars: RedactedVarNames(
                        req.env_vars_select
                            .iter()
                            .chain(req.env_vars_filter.iter())
                            .cloned()
                            .collect(),
                    ),
                });
                self.task_txs
                    .simple
                    .send(SimpleProxyMessage::GetEnvReq(message_id, layer_id, req))
                    .await
            }
            LayerToProxyMessage::CallTimings(snapshot) => {
                if let Some(recorder) = &mut self.call_timings {
                    recorder.timings().layer_snapshot(layer_id, snapshot);
                    recorder.publish();
                }
            }
            other => Err(ProxyRuntimeError::UnexpectedLayerMessage(other))?,
        }

        Ok(())
    }

    #[tracing::instrument(level = "trace", skip(self))]
    async fn handle_connection_refresh(
        &mut self,
        kind: ConnectionRefresh,
    ) -> Result<(), ProxyRuntimeError> {
        self.task_txs
            .ping_pong
            .send(PingPongMessage::ConnectionRefresh(
                kind.clone_with_another_handle(),
            ))
            .await;

        self.task_txs
            .files
            .send(FilesProxyMessage::ConnectionRefresh(
                kind.clone_with_another_handle(),
            ))
            .await;

        self.task_txs
            .incoming
            .send(IncomingProxyMessage::ConnectionRefresh(
                kind.clone_with_another_handle(),
            ))
            .await;

        self.task_txs
            .outgoing
            .send(OutgoingProxyMessage::ConnectionRefresh(
                kind.clone_with_another_handle(),
            ))
            .await;

        self.task_txs
            .simple
            .send(SimpleProxyMessage::ConnectionRefresh(
                kind.clone_with_another_handle(),
            ))
            .await;

        match kind {
            ConnectionRefresh::Start => {
                // Initialise default reconnect message queue
                self.reconnect_task_queue.get_or_insert_default();
            }
            ConnectionRefresh::End(new_agent_tx) => {
                self.reconnect_task_queue.as_ref().unwrap_or_else(|| {
                    tracing::error!("Unexpected state: agent reconnect finished without correctly initializing a reconnect");
                    panic!("agent reconnect finished without correctly initializing a reconnect");
                });

                self.agent_tx = new_agent_tx;

                self.agent_tx
                    .send(ClientMessage::SwitchProtocolVersion(
                        self.protocol_version
                            .as_ref()
                            .unwrap_or(&mirrord_protocol::VERSION)
                            .clone(),
                    ))
                    .await;
            }
            ConnectionRefresh::Request => {
                self.task_txs
                    .agent
                    .send(AgentConnectionMessage::RequestReconnect)
                    .await;
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod test {
    #[cfg(unix)]
    use std::collections::HashMap;
    #[cfg(unix)]
    use std::{
        io::{BufRead, BufReader},
        os::unix::process::CommandExt,
        process::Stdio,
    };
    use std::{net::SocketAddr, path::PathBuf, time::Duration};

    use futures::{SinkExt, StreamExt, TryStreamExt};
    use hyper::{HeaderMap, Method, StatusCode, Uri, Version};
    use mirrord_analytics::NullReporter;
    #[cfg(unix)]
    use mirrord_command::resolve_command;
    use mirrord_command::resolve_tokio_command;
    use mirrord_config::{
        LayerFileConfig, config::MirrordConfig, experimental::ExperimentalFileConfig,
    };
    #[cfg(unix)]
    use mirrord_intproxy_protocol::LayerId;
    use mirrord_intproxy_protocol::{
        IncomingRequest, LayerToProxyMessage, LocalMessage, NetProtocol, NewSessionRequest,
        OutgoingConnectRequest, OutgoingConnectRequestMetadata, OutgoingConnectResponse,
        OutgoingRequest, OutgoingResponse, PortSubscribe, PortSubscription, ProcessInfo,
        ProxyToLayerMessage,
        codec::{AsyncDecoder, AsyncEncoder},
    };
    use mirrord_protocol::{
        ClientMessage, DaemonMessage, ErrorKindInternal, FileRequest, FileResponse, RemoteIOError,
        ResponseError, VERSION,
        dns::{AddressFamily, GetAddrInfoRequestV2, GetAddrInfoResponse, SockType},
        file::{CloseFileRequest, OpenFileRequest, OpenFileResponse, StatFsRequestV2},
        outgoing::{LayerConnectV2, SocketAddress, tcp::LayerTcpOutgoing},
        tcp::{
            ChunkedRequest, ChunkedRequestBodyV1, ChunkedRequestStartV2, DaemonTcp,
            HttpRequestMetadata, HttpResponse, IncomingTrafficTransportType, InternalHttpBodyFrame,
            InternalHttpBodyNew, InternalHttpRequest, InternalHttpResponse, LayerTcpSteal,
            StealType,
        },
    };
    use mirrord_protocol_io::{Client, Connection, ConnectionOutput};
    #[cfg(unix)]
    use nix::unistd::{Pid, getsid, setsid};
    #[cfg(unix)]
    use tokio::sync::broadcast;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{
            TcpListener, TcpStream,
            tcp::{OwnedReadHalf, OwnedWriteHalf},
        },
        sync::{mpsc, watch},
    };
    #[cfg(unix)]
    use tokio_util::sync::CancellationToken;

    use crate::{
        IntProxy, IntProxyIntervals,
        agent_conn::{
            AgentConnectInfo, AgentConnectInfoDiscriminants, AgentConnection, ReconnectFlow,
        },
        session_monitor::{MonitorTx, chaos::ChaosWatcherRx},
    };
    #[cfg(unix)]
    use crate::{main_tasks::MainTaskId, session_monitor::MonitorEvent};

    /// A finished connection must not leave a stale PID in the shutdown set, while another
    /// registration sharing that PID must remain eligible for termination.
    #[cfg(unix)]
    #[test]
    fn quiescence_discards_finished_layer_registration() {
        let mut layers = super::ShutdownLayers {
            layer_pids: HashMap::from([(LayerId(1), 1337), (LayerId(2), 1337)]),
            error: None,
            accepted_layers: Vec::new(),
        };
        super::collect_shutdown_update(
            (
                MainTaskId::LayerConnection(LayerId(1)),
                crate::background_tasks::TaskUpdate::Finished(Ok(())),
            ),
            &mut layers,
        );
        assert_eq!(layers.pids(), std::collections::HashSet::from([1337]));
        super::collect_shutdown_update(
            (
                MainTaskId::LayerConnection(LayerId(2)),
                crate::background_tasks::TaskUpdate::Finished(Ok(())),
            ),
            &mut layers,
        );
        assert!(layers.pids().is_empty());
    }

    /// Verifies that [`IntProxy`] waits with processing layers' requests
    /// until [`mirrord_protocol`] version is negotiated.
    ///
    /// # TODO
    ///
    /// This test does a short sleep.
    /// Once intproxy exposes its state in some way, we can remove it.
    #[tokio::test]
    async fn intproxy_waits_for_protocol_version() {
        let listener = TcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap())
            .await
            .unwrap();
        let proxy_addr = listener.local_addr().unwrap();

        let (connection, proxy_tx, proxy_rx) = Connection::dummy();

        let agent_conn = AgentConnection {
            connection,
            reconnect: ReconnectFlow::Break(AgentConnectInfoDiscriminants::DirectKubernetes),
        };

        let (_, chaos_rx) = watch::channel(Default::default());

        let proxy = IntProxy::new_with_connection(
            agent_conn,
            listener,
            4096,
            Default::default(),
            IntProxyIntervals {
                ping: IntProxy::PING_INTERVAL,
                process_logging: Duration::from_secs(60),
            },
            &ExperimentalFileConfig::default()
                .generate_config(&mut Default::default())
                .unwrap(),
            MonitorTx::disabled(),
            ChaosWatcherRx::new(chaos_rx),
        );
        let proxy_handle = tokio::spawn(proxy.run(Duration::from_secs(60), Duration::ZERO));

        match proxy_rx.next().await.unwrap() {
            ClientMessage::SwitchProtocolVersion(version) => {
                assert_eq!(version, *mirrord_protocol::VERSION)
            }
            other => panic!("unexpected client message from the proxy: {other:?}"),
        }

        let conn = TcpStream::connect(proxy_addr).await.unwrap();
        let mut codec = mirrord_intproxy_protocol::codec::make_async_framed::<
            LocalMessage<LayerToProxyMessage>,
            LocalMessage<ProxyToLayerMessage>,
        >(conn);
        codec
            .0
            .send(LocalMessage {
                message_id: 0,
                inner: LayerToProxyMessage::NewSession(NewSessionRequest {
                    process_info: ProcessInfo {
                        pid: 1337,
                        parent_pid: 1336,
                        name: "hello there".into(),
                        cmdline: vec!["hello there".into()],
                        loaded: true,
                    },
                    parent_layer: None,
                }),
            })
            .await
            .unwrap();
        match codec.1.next().await.unwrap().unwrap() {
            LocalMessage {
                message_id: 0,
                inner: ProxyToLayerMessage::NewSession(..),
            } => {}
            other => panic!("unexpected local message from the proxy: {other:?}"),
        }

        codec
            .0
            .send(LocalMessage {
                message_id: 1,
                inner: LayerToProxyMessage::File(FileRequest::StatFsV2(StatFsRequestV2 {
                    path: PathBuf::from("/some/path"),
                })),
            })
            .await
            .unwrap();

        // To make sure that the proxy has a chance to do progress.
        // If the proxy was not waiting for agent protocol version,
        // it would surely respond to our previous request here.
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                match proxy_rx.next().await.unwrap() {
                    ClientMessage::Ping => {
                        proxy_tx.send(DaemonMessage::Pong).await.unwrap();
                    }
                    other => panic!("unexpected client message from the proxy: {other:?}"),
                }
            }
        })
        .await
        .unwrap_err();

        proxy_tx
            .send(DaemonMessage::SwitchProtocolVersionResponse(
                mirrord_protocol::VERSION.clone(),
            ))
            .await
            .unwrap();

        loop {
            match proxy_rx.next().await.unwrap() {
                ClientMessage::Ping => {
                    proxy_tx.send(DaemonMessage::Pong).await.unwrap();
                }
                ClientMessage::ReadyForLogs => {}
                ClientMessage::FileRequest(FileRequest::StatFsV2(StatFsRequestV2 { path })) => {
                    assert_eq!(path, PathBuf::from("/some/path"));
                    break;
                }
                other => panic!("unexpected client message from the proxy: {other:?}"),
            }
        }

        std::mem::drop(codec);

        proxy_handle.await.unwrap().unwrap();
    }
    /// Spawns a process for a test to register as its layer.
    ///
    /// When the [`IntProxy`] fails, it terminates every registered process, so a test that makes
    /// it fail must register a process it owns, not a made-up pid that may belong to another
    /// process on the machine.
    fn spawn_layer_process() -> tokio::process::Child {
        #[cfg(unix)]
        let mut command = resolve_tokio_command("sleep");
        #[cfg(unix)]
        command.arg("60");
        #[cfg(windows)]
        let mut command = resolve_tokio_command("ping");
        #[cfg(windows)]
        command.args(["-n", "60", "127.0.0.1"]);

        command
            .stdout(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    }

    /// Verifies that [`IntProxy`] goes in failover state when a runtime error happens
    #[tokio::test]
    async fn switch_to_failover() {
        let layer_process = spawn_layer_process();
        let listener = TcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap())
            .await
            .unwrap();
        let proxy_addr = listener.local_addr().unwrap();

        let (connection, proxy_tx, _proxy_rx) = Connection::dummy();

        let agent_conn = AgentConnection {
            connection,
            reconnect: ReconnectFlow::Break(AgentConnectInfoDiscriminants::DirectKubernetes),
        };

        let (_, chaos_rx) = watch::channel(Default::default());

        let proxy = IntProxy::new_with_connection(
            agent_conn,
            listener,
            4096,
            Default::default(),
            IntProxyIntervals {
                ping: IntProxy::PING_INTERVAL,
                process_logging: Duration::from_secs(60),
            },
            &ExperimentalFileConfig::default()
                .generate_config(&mut Default::default())
                .unwrap(),
            MonitorTx::disabled(),
            ChaosWatcherRx::new(chaos_rx),
        );
        let proxy_handle = tokio::spawn(proxy.run(Duration::from_secs(60), Duration::ZERO));

        let conn = TcpStream::connect(proxy_addr).await.unwrap();
        let (mut encoder, mut decoder) = mirrord_intproxy_protocol::codec::make_async_framed::<
            LocalMessage<LayerToProxyMessage>,
            LocalMessage<ProxyToLayerMessage>,
        >(conn);

        encoder
            .send(LocalMessage {
                message_id: 0,
                inner: LayerToProxyMessage::NewSession(NewSessionRequest {
                    process_info: ProcessInfo {
                        pid: i32::try_from(layer_process.id().unwrap()).unwrap(),
                        parent_pid: i32::try_from(std::process::id()).unwrap(),
                        name: "hello there".into(),
                        cmdline: vec!["hello there".into()],
                        loaded: true,
                    },
                    parent_layer: None,
                }),
            })
            .await
            .unwrap();
        match decoder.next().await.unwrap().unwrap() {
            LocalMessage {
                message_id: 0,
                inner: ProxyToLayerMessage::NewSession(..),
            } => {}
            other => panic!("unexpected local message from the proxy: {other:?}"),
        }

        proxy_tx
            .send(DaemonMessage::SwitchProtocolVersionResponse(
                mirrord_protocol::VERSION.clone(),
            ))
            .await
            .unwrap();

        proxy_tx
            .send(DaemonMessage::Close("no reason".to_owned()))
            .await
            .unwrap();

        encoder
            .send(LocalMessage {
                message_id: 1,
                inner: LayerToProxyMessage::File(FileRequest::StatFsV2(StatFsRequestV2 {
                    path: PathBuf::from("/some/path"),
                })),
            })
            .await
            .unwrap();

        match decoder.next().await.unwrap().unwrap() {
            LocalMessage {
                message_id: 1,
                inner: ProxyToLayerMessage::ProxyFailed { .. },
            } => {}
            other => panic!("unexpected local message from the proxy: {other:?}"),
        }

        std::mem::drop((encoder, decoder));

        proxy_handle.await.unwrap().unwrap();
    }

    /// Verifies that the layer gets an answer to its closes when the [`IntProxy`] fails, both to a
    /// close the agent got but never answered, and to a close sent after the proxy failed.
    ///
    /// From [`CLOSE_RESPONSE_VERSION`](mirrord_protocol::file::CLOSE_RESPONSE_VERSION) on, the
    /// layer waits for the answer to a close, so a close left unanswered blocks the application.
    #[tokio::test]
    async fn failover_answers_closes() {
        let layer_process = spawn_layer_process();
        let listener = TcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap())
            .await
            .unwrap();
        let proxy_addr = listener.local_addr().unwrap();

        let (connection, to_proxy, from_proxy) = Connection::dummy();

        let agent_conn = AgentConnection {
            connection,
            reconnect: ReconnectFlow::Break(AgentConnectInfoDiscriminants::DirectKubernetes),
        };

        let (_, chaos_rx) = watch::channel(Default::default());

        let proxy = IntProxy::new_with_connection(
            agent_conn,
            listener,
            4096,
            Default::default(),
            IntProxyIntervals {
                ping: IntProxy::PING_INTERVAL,
                process_logging: Duration::from_secs(60),
            },
            &ExperimentalFileConfig::default()
                .generate_config(&mut Default::default())
                .unwrap(),
            MonitorTx::disabled(),
            ChaosWatcherRx::new(chaos_rx),
        );
        let proxy_handle = tokio::spawn(proxy.run(Duration::from_secs(60), Duration::ZERO));

        let conn = TcpStream::connect(proxy_addr).await.unwrap();
        let (mut encoder, mut decoder) = mirrord_intproxy_protocol::codec::make_async_framed::<
            LocalMessage<LayerToProxyMessage>,
            LocalMessage<ProxyToLayerMessage>,
        >(conn);

        encoder
            .send(LocalMessage {
                message_id: 0,
                inner: LayerToProxyMessage::NewSession(NewSessionRequest {
                    process_info: ProcessInfo {
                        pid: i32::try_from(layer_process.id().unwrap()).unwrap(),
                        parent_pid: i32::try_from(std::process::id()).unwrap(),
                        name: "hello there".into(),
                        cmdline: vec!["hello there".into()],
                        loaded: true,
                    },
                    parent_layer: None,
                }),
            })
            .await
            .unwrap();

        // The proxy holds the requests of the layer until the agent answers this, so the files
        // proxy knows that the agent answers closes by the time the first request reaches it.
        switch_protocol_version(&to_proxy, &from_proxy).await;

        match decoder.next().await.unwrap().unwrap() {
            LocalMessage {
                message_id: 0,
                inner: ProxyToLayerMessage::NewSession(..),
            } => {}
            other => panic!("unexpected local message from the proxy: {other:?}"),
        }

        let open = FileRequest::Open(OpenFileRequest {
            path: "/some/file".into(),
            open_options: Default::default(),
        });
        encoder
            .send(LocalMessage {
                message_id: 1,
                inner: LayerToProxyMessage::File(open.clone()),
            })
            .await
            .unwrap();
        assert_eq!(
            next_proxy_msg(&to_proxy, &from_proxy).await,
            ClientMessage::FileRequest(open),
        );
        to_proxy
            .send(DaemonMessage::File(FileResponse::Open(Ok(
                OpenFileResponse { fd: 0 },
            ))))
            .await
            .unwrap();
        match decoder.next().await.unwrap().unwrap() {
            LocalMessage {
                message_id: 1,
                inner: ProxyToLayerMessage::File(FileResponse::Open(Ok(..))),
            } => {}
            other => panic!("unexpected local message from the proxy: {other:?}"),
        }

        // The agent gets this close, but fails before it answers.
        let close = FileRequest::Close(CloseFileRequest { fd: 0 });
        encoder
            .send(LocalMessage {
                message_id: 2,
                inner: LayerToProxyMessage::File(close.clone()),
            })
            .await
            .unwrap();
        assert_eq!(
            next_proxy_msg(&to_proxy, &from_proxy).await,
            ClientMessage::FileRequest(close.clone()),
        );
        to_proxy
            .send(DaemonMessage::Close("no reason".to_owned()))
            .await
            .unwrap();
        match decoder.next().await.unwrap().unwrap() {
            LocalMessage {
                message_id: 2,
                inner: ProxyToLayerMessage::ProxyFailed { .. },
            } => {}
            other => panic!("unexpected local message from the proxy: {other:?}"),
        }

        // A close that reaches the proxy after it failed.
        encoder
            .send(LocalMessage {
                message_id: 3,
                inner: LayerToProxyMessage::File(close),
            })
            .await
            .unwrap();
        match decoder.next().await.unwrap().unwrap() {
            LocalMessage {
                message_id: 3,
                inner: ProxyToLayerMessage::ProxyFailed { .. },
            } => {}
            other => panic!("unexpected local message from the proxy: {other:?}"),
        }

        std::mem::drop((encoder, decoder));

        proxy_handle.await.unwrap().unwrap();
    }

    /// Verifies that [`IntProxy::run`] gives up on its first layer in time while the agent keeps
    /// answering pings.
    #[tokio::test(start_paused = true)]
    async fn startup_fail() {
        const FIRST_TIMEOUT: Duration = Duration::from_secs(60);

        let listener = TcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap())
            .await
            .unwrap();

        let (connection, proxy_tx, proxy_rx) = Connection::dummy();

        tokio::spawn(async move {
            while let Some(message) = proxy_rx.next().await {
                let response = match message {
                    ClientMessage::SwitchProtocolVersion(version) => {
                        DaemonMessage::SwitchProtocolVersionResponse(version)
                    }
                    ClientMessage::Ping => DaemonMessage::Pong,
                    _ => continue,
                };

                if proxy_tx.send(response).await.is_err() {
                    break;
                }
            }
        });

        let agent_conn = AgentConnection {
            connection,
            reconnect: ReconnectFlow::Break(AgentConnectInfoDiscriminants::DirectKubernetes),
        };

        let (_, chaos_rx) = watch::channel(Default::default());

        let proxy = IntProxy::new_with_connection(
            agent_conn,
            listener,
            4096,
            Default::default(),
            IntProxyIntervals {
                ping: IntProxy::PING_INTERVAL,
                process_logging: Duration::from_secs(60),
            },
            &ExperimentalFileConfig::default()
                .generate_config(&mut Default::default())
                .unwrap(),
            MonitorTx::disabled(),
            ChaosWatcherRx::new(chaos_rx),
        );
        let started = tokio::time::Instant::now();

        let result = tokio::time::timeout(
            FIRST_TIMEOUT + IntProxy::PING_INTERVAL,
            proxy.run(FIRST_TIMEOUT, Duration::ZERO),
        )
        .await
        .expect("agent traffic kept the proxy waiting for its first layer");

        assert!(matches!(
            result,
            Err(crate::error::ProxyStartupError::ConnectionAcceptTimeout)
        ));
        assert!(started.elapsed() >= FIRST_TIMEOUT);
    }

    /// Verifies that a timeout too large for a deadline never runs out instead of panicking.
    #[tokio::test(start_paused = true)]
    async fn unrepresentable_idle_timeout_never_expires() {
        let unlimited = Duration::from_secs(u64::MAX);
        let mut idle = super::IdleTimeout::new(unlimited, unlimited);

        tokio::time::timeout(Duration::from_secs(3600), idle.expired(false))
            .await
            .expect_err("the first-connection timeout ran out");

        idle.observe(true);
        idle.observe(false);

        tokio::time::timeout(Duration::from_secs(3600), idle.expired(true))
            .await
            .expect_err("the idle timeout ran out");
    }

    /// Neither natural timeout may drop a decoded layer merely because its registration is still
    /// queued. The test keeps the socket open so only intproxy's own cleanup can stop the child.
    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_terminates_queued_layer_without_cancellation() {
        for first_timeout in [true, false] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let proxy_addr = listener.local_addr().unwrap();
            let (connection, _proxy_tx, _proxy_rx) = Connection::dummy();
            let agent_conn = AgentConnection {
                connection,
                reconnect: ReconnectFlow::Break(AgentConnectInfoDiscriminants::DirectKubernetes),
            };
            let (_, chaos_rx) = watch::channel(Default::default());
            let mut proxy = IntProxy::new_with_connection(
                agent_conn,
                listener,
                4096,
                Default::default(),
                IntProxyIntervals {
                    ping: IntProxy::PING_INTERVAL,
                    process_logging: Duration::from_secs(60),
                },
                &ExperimentalFileConfig::default()
                    .generate_config(&mut Default::default())
                    .unwrap(),
                MonitorTx::disabled(),
                ChaosWatcherRx::new(chaos_rx),
            );
            proxy.any_connection_accepted = !first_timeout;
            proxy
                .background_tasks
                .suspend_messages(MainTaskId::LayerInitializer);

            let mut child = resolve_command("sleep").arg("30").spawn().unwrap();
            let pid = i32::try_from(child.id()).unwrap();
            let conn = TcpStream::connect(proxy_addr).await.unwrap();
            let (mut encoder, mut decoder) = mirrord_intproxy_protocol::codec::make_async_framed::<
                LocalMessage<LayerToProxyMessage>,
                LocalMessage<ProxyToLayerMessage>,
            >(conn);
            encoder
                .send(LocalMessage {
                    message_id: 0,
                    inner: LayerToProxyMessage::NewSession(NewSessionRequest {
                        process_info: ProcessInfo {
                            pid,
                            parent_pid: i32::try_from(std::process::id()).unwrap(),
                            name: "timeout-layer".to_owned(),
                            cmdline: Vec::new(),
                            loaded: true,
                        },
                        parent_layer: None,
                    }),
                })
                .await
                .unwrap();
            assert!(matches!(
                decoder.next().await.unwrap().unwrap(),
                LocalMessage {
                    inner: ProxyToLayerMessage::NewSession(_),
                    ..
                }
            ));

            let result = tokio::time::timeout(
                Duration::from_secs(5),
                proxy.run_with_shutdown(
                    if first_timeout {
                        Duration::ZERO
                    } else {
                        Duration::from_secs(60)
                    },
                    if first_timeout {
                        Duration::from_secs(60)
                    } else {
                        Duration::ZERO
                    },
                    CancellationToken::new(),
                ),
            )
            .await
            .expect("proxy timeout did not drain queued registration");
            if first_timeout {
                assert!(matches!(
                    result,
                    Err(crate::error::ProxyStartupError::ConnectionAcceptTimeout)
                ));
            } else {
                result.unwrap();
            }
            let status = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Some(status) = child.try_wait().unwrap() {
                        break status;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("queued layer process survived natural timeout");
            assert!(!status.success());
            std::mem::drop((encoder, decoder));
        }
    }

    /// Cancellation targets registered layer pids directly, including processes that escaped the
    /// user command's process group by creating a separate session.
    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_terminates_registered_layer_outside_process_group() {
        let listener = TcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap())
            .await
            .unwrap();
        let proxy_addr = listener.local_addr().unwrap();

        let (connection, proxy_tx, proxy_rx) = Connection::dummy();
        let agent_conn = AgentConnection {
            connection,
            reconnect: ReconnectFlow::Break(AgentConnectInfoDiscriminants::DirectKubernetes),
        };
        let (_, chaos_rx) = watch::channel(Default::default());
        let (monitor_events, mut monitor_rx) = broadcast::channel(1);
        let proxy = IntProxy::new_with_connection(
            agent_conn,
            listener,
            4096,
            Default::default(),
            IntProxyIntervals {
                ping: IntProxy::PING_INTERVAL,
                process_logging: Duration::from_secs(60),
            },
            &ExperimentalFileConfig::default()
                .generate_config(&mut Default::default())
                .unwrap(),
            MonitorTx::from_sender(monitor_events),
            ChaosWatcherRx::new(chaos_rx),
        );

        let mut command = resolve_command("sh");
        command
            .args(["-c", "echo ready; exec sleep 30"])
            .stdout(Stdio::piped());
        // SAFETY: `pre_exec` only invokes the async-signal-safe `setsid` syscall. The readiness
        // message below is emitted after this hook, proving the child has entered its new session
        // before the pid is registered with the intproxy.
        unsafe {
            command.pre_exec(|| setsid().map(|_| ()).map_err(std::io::Error::from));
        }
        let mut child = command.spawn().unwrap();
        let child_pid = i32::try_from(child.id()).unwrap();
        let mut ready = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready.trim(), "ready");
        assert_eq!(
            getsid(Some(Pid::from_raw(child_pid))).unwrap().as_raw(),
            child_pid
        );
        assert_ne!(getsid(None).unwrap().as_raw(), child_pid);

        let shutdown = CancellationToken::new();
        let proxy_handle = tokio::spawn(proxy.run_with_shutdown(
            Duration::from_secs(60),
            Duration::from_secs(60),
            shutdown.clone(),
        ));
        assert!(matches!(
            proxy_rx.next().await.unwrap(),
            ClientMessage::SwitchProtocolVersion(_)
        ));
        proxy_tx
            .send(DaemonMessage::SwitchProtocolVersionResponse(
                mirrord_protocol::VERSION.clone(),
            ))
            .await
            .unwrap();

        let conn = TcpStream::connect(proxy_addr).await.unwrap();
        let (mut encoder, mut decoder) = mirrord_intproxy_protocol::codec::make_async_framed::<
            LocalMessage<LayerToProxyMessage>,
            LocalMessage<ProxyToLayerMessage>,
        >(conn);
        encoder
            .send(LocalMessage {
                message_id: 0,
                inner: LayerToProxyMessage::NewSession(NewSessionRequest {
                    process_info: ProcessInfo {
                        pid: child_pid,
                        parent_pid: i32::try_from(std::process::id()).unwrap(),
                        name: "escaped-layer".to_owned(),
                        cmdline: vec!["sleep".to_owned(), "30".to_owned()],
                        loaded: true,
                    },
                    parent_layer: None,
                }),
            })
            .await
            .unwrap();
        assert!(matches!(
            decoder.next().await.unwrap().unwrap(),
            LocalMessage {
                message_id: 0,
                inner: ProxyToLayerMessage::NewSession(_),
            }
        ));
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), monitor_rx.recv())
                .await
                .unwrap()
                .unwrap(),
            MonitorEvent::LayerConnected { pid, .. } if pid == child_pid as u32
        ));

        shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(5), proxy_handle)
            .await
            .expect("intproxy did not shut down after cancellation")
            .unwrap()
            .unwrap();

        let status = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(status) = child.try_wait().unwrap() {
                    break status;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("registered layer process survived intproxy shutdown");
        assert!(!status.success());

        // Keep both layer halves alive until shutdown completes, so socket disconnection cannot be
        // what caused the registered process to exit.
        std::mem::drop((encoder, decoder));
    }

    struct ReconnectTestSetup {
        proxy_addr: SocketAddr,
        conn_tx: mpsc::Sender<(mpsc::Sender<DaemonMessage>, ConnectionOutput<Client>)>,
        conn_rx: mpsc::Receiver<(mpsc::Sender<DaemonMessage>, ConnectionOutput<Client>)>,
        from_layer: AsyncEncoder<LocalMessage<LayerToProxyMessage>, OwnedWriteHalf>,
        to_layer: AsyncDecoder<LocalMessage<ProxyToLayerMessage>, OwnedReadHalf>,
    }

    async fn setup_reconnect_test(idle_timeout: Duration) -> ReconnectTestSetup {
        let listener = TcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap())
            .await
            .unwrap();

        let (conn_tx, conn_rx) = mpsc::channel(1);

        let config = LayerFileConfig::default()
            .generate_config(&mut Default::default())
            .unwrap();

        let agent_conn = AgentConnection::new(
            &config,
            AgentConnectInfo::Dummy(conn_tx.clone()),
            None,
            &mut NullReporter::default(),
        )
        .await
        .unwrap();

        let proxy_addr = listener.local_addr().unwrap();
        let conn = TcpStream::connect(proxy_addr).await.unwrap();

        let (mut from_layer, mut to_layer) = mirrord_intproxy_protocol::codec::make_async_framed::<
            LocalMessage<LayerToProxyMessage>,
            LocalMessage<ProxyToLayerMessage>,
        >(conn);

        from_layer
            .send(LocalMessage {
                message_id: 0,
                inner: LayerToProxyMessage::NewSession(NewSessionRequest {
                    process_info: ProcessInfo {
                        pid: 1337,
                        parent_pid: 1336,
                        name: "hello there".into(),
                        cmdline: vec!["hello there".into()],
                        loaded: true,
                    },
                    parent_layer: None,
                }),
            })
            .await
            .unwrap();

        let (_, chaos_rx) = watch::channel(Default::default());

        let proxy = IntProxy::new_with_connection(
            agent_conn,
            listener,
            4096,
            Default::default(),
            IntProxyIntervals {
                ping: IntProxy::PING_INTERVAL,
                process_logging: Duration::from_secs(60),
            },
            &ExperimentalFileConfig::default()
                .generate_config(&mut Default::default())
                .unwrap(),
            MonitorTx::disabled(),
            ChaosWatcherRx::new(chaos_rx),
        );
        tokio::spawn(proxy.run(Duration::from_millis(100), idle_timeout));

        match to_layer.next().await.unwrap().unwrap() {
            LocalMessage {
                message_id: 0,
                inner: ProxyToLayerMessage::NewSession(..),
            } => {}
            other => panic!("unexpected local message from the proxy: {other:?}"),
        }

        ReconnectTestSetup {
            proxy_addr,
            conn_tx,
            from_layer,
            to_layer,
            conn_rx,
        }
    }

    async fn next_proxy_msg(
        to_proxy: &mpsc::Sender<DaemonMessage>,
        from_proxy: &ConnectionOutput<Client>,
    ) -> ClientMessage {
        loop {
            match from_proxy.next().await.unwrap() {
                ClientMessage::Ping => to_proxy.send(DaemonMessage::Pong).await.unwrap(),
                ClientMessage::ReadyForLogs => (),
                other => return other,
            }
        }
    }

    async fn switch_protocol_version(
        to_proxy: &mpsc::Sender<DaemonMessage>,
        from_proxy: &ConnectionOutput<Client>,
    ) {
        assert_eq!(
            next_proxy_msg(to_proxy, from_proxy).await,
            ClientMessage::SwitchProtocolVersion(VERSION.clone()),
        );

        to_proxy
            .send(DaemonMessage::SwitchProtocolVersionResponse(
                mirrord_protocol::VERSION.clone(),
            ))
            .await
            .unwrap();
    }

    /// Verifies that [`IntProxy`] reconnects and restores state (port subscriptions) correctly
    #[tokio::test]
    #[rstest::rstest]
    async fn reconnect_restore_subscriptions() {
        let ReconnectTestSetup {
            mut conn_rx,
            mut from_layer,
            mut to_layer,
            ..
        } = setup_reconnect_test(Duration::ZERO).await;

        let (mut to_proxy, mut from_proxy) = conn_rx.recv().await.unwrap();

        // Subscribe to a port so we can later confirm that it
        // restores the subscription after the reconnect.
        from_layer
            .send(LocalMessage {
                message_id: 0,
                inner: LayerToProxyMessage::Incoming(IncomingRequest::PortSubscribe(
                    PortSubscribe {
                        listening_on: "0.0.0.0:42069"
                            .parse::<std::net::SocketAddr>()
                            .unwrap()
                            .into(),
                        subscription: PortSubscription::Steal(StealType::All(42069)),
                    },
                )),
            })
            .await
            .unwrap();

        switch_protocol_version(&to_proxy, &from_proxy).await;

        assert_eq!(
            next_proxy_msg(&to_proxy, &from_proxy).await,
            ClientMessage::TcpSteal(LayerTcpSteal::PortSubscribe(StealType::All(42069)))
        );

        to_proxy
            .send(DaemonMessage::TcpSteal(DaemonTcp::SubscribeResult(Ok(
                42069,
            ))))
            .await
            .unwrap();

        // Run multiple times for good measure
        for _ in 0..3 {
            // Simulate dropping the connection
            drop(to_proxy);

            // The intproxy (AgentConnection to be exact) should now try to reconnect.
            // We'll receive the new dummy connection from conn_rx.

            (to_proxy, from_proxy) = conn_rx.recv().await.unwrap();

            switch_protocol_version(&to_proxy, &from_proxy).await;

            assert_eq!(
                next_proxy_msg(&to_proxy, &from_proxy).await,
                ClientMessage::TcpSteal(LayerTcpSteal::PortSubscribe(StealType::All(42069)))
            );

            to_proxy
                .send(DaemonMessage::TcpSteal(DaemonTcp::SubscribeResult(Ok(
                    42069,
                ))))
                .await
                .unwrap();

            assert!(matches!(
                to_layer.try_next().await,
                Ok(Some(LocalMessage {
                    message_id: 0,
                    inner: ProxyToLayerMessage::Incoming(
                        mirrord_intproxy_protocol::IncomingResponse::PortSubscribe(Ok(()))
                    )
                }))
            ));
        }
    }

    /// Verifies that [`IntProxy`] reconnects correctly when a pong is no received.
    #[tokio::test]
    #[rstest::rstest]
    async fn reconnect_on_lost_ping(#[values(true, false)] drop_explicitly: bool) {
        let ReconnectTestSetup {
            mut conn_rx,
            // Keep the connection so intproxy doesn't exit
            from_layer: _from_layer,
            ..
        } = setup_reconnect_test(Duration::ZERO).await;

        let (to_proxy, from_proxy) = conn_rx.recv().await.unwrap();

        switch_protocol_version(&to_proxy, &from_proxy).await;

        assert_eq!(from_proxy.next().await, Some(ClientMessage::ReadyForLogs));
        assert_eq!(from_proxy.next().await, Some(ClientMessage::Ping));

        // Don't respond to pings.
        if drop_explicitly {
            drop(to_proxy);
        }

        // We should get a reconnect.

        let (to_proxy, from_proxy) = conn_rx.recv().await.unwrap();

        switch_protocol_version(&to_proxy, &from_proxy).await;

        assert_eq!(from_proxy.next().await, Some(ClientMessage::ReadyForLogs));
        assert_eq!(from_proxy.next().await, Some(ClientMessage::Ping));
    }

    /// Verifies that a layer connecting while [`IntProxy`] reconnects to the agent keeps the proxy
    /// alive past its idle timeout.
    #[tokio::test]
    async fn layer_queued_during_reconnect_outlives_idle_timeout() {
        const IDLE_TIMEOUT: Duration = Duration::from_secs(1);

        let ReconnectTestSetup {
            proxy_addr,
            conn_tx,
            mut conn_rx,
            mut from_layer,
            to_layer,
        } = setup_reconnect_test(IDLE_TIMEOUT).await;

        let (to_proxy, from_proxy) = conn_rx.recv().await.unwrap();

        switch_protocol_version(&to_proxy, &from_proxy).await;

        let file_request = FileRequest::Open(OpenFileRequest {
            path: "/some/file".into(),
            open_options: Default::default(),
        });
        from_layer
            .send(LocalMessage {
                message_id: 1,
                inner: LayerToProxyMessage::File(file_request.clone()),
            })
            .await
            .unwrap();

        assert_eq!(
            next_proxy_msg(&to_proxy, &from_proxy).await,
            ClientMessage::FileRequest(file_request.clone())
        );

        // `conn_rx` holds one connection, so a parked one stalls the reconnect until it is
        // received.
        let (_, parked_tx, parked_rx) = Connection::<Client>::dummy();
        conn_tx.send((parked_tx, parked_rx)).await.unwrap();
        std::mem::drop((to_proxy, from_proxy));
        tokio::time::sleep(IDLE_TIMEOUT).await;

        let conn = TcpStream::connect(proxy_addr).await.unwrap();
        let (mut encoder, mut decoder) = mirrord_intproxy_protocol::codec::make_async_framed::<
            LocalMessage<LayerToProxyMessage>,
            LocalMessage<ProxyToLayerMessage>,
        >(conn);

        encoder
            .send(LocalMessage {
                message_id: 0,
                inner: LayerToProxyMessage::NewSession(NewSessionRequest {
                    process_info: ProcessInfo {
                        pid: 1338,
                        parent_pid: 1336,
                        name: "queued layer".into(),
                        cmdline: vec!["queued layer".into()],
                        loaded: true,
                    },
                    parent_layer: None,
                }),
            })
            .await
            .unwrap();
        assert!(matches!(
            decoder.next().await.unwrap().unwrap(),
            LocalMessage {
                message_id: 0,
                inner: ProxyToLayerMessage::NewSession(_),
            }
        ));

        std::mem::drop((from_layer, to_layer));

        tokio::time::timeout(IDLE_TIMEOUT * 2, decoder.next())
            .await
            .expect_err("the proxy dropped a layer that was waiting for the agent reconnect");

        conn_rx.recv().await.unwrap();
        let (to_proxy, from_proxy) = conn_rx.recv().await.unwrap();

        switch_protocol_version(&to_proxy, &from_proxy).await;

        encoder
            .send(LocalMessage {
                message_id: 1,
                inner: LayerToProxyMessage::File(file_request.clone()),
            })
            .await
            .unwrap();

        assert_eq!(
            next_proxy_msg(&to_proxy, &from_proxy).await,
            ClientMessage::FileRequest(file_request)
        );
    }

    /// Verifies that [`IntProxy`] reconnects correctly while waiting for a fileops response.
    #[tokio::test]
    #[rstest::rstest]
    async fn reconnect_during_fileop() {
        let ReconnectTestSetup {
            mut conn_rx,
            // Keep the connection so intproxy doesn't exit
            mut from_layer,
            mut to_layer,
            ..
        } = setup_reconnect_test(Duration::ZERO).await;

        let (to_proxy, from_proxy) = conn_rx.recv().await.unwrap();

        switch_protocol_version(&to_proxy, &from_proxy).await;

        let file_request = FileRequest::Open(OpenFileRequest {
            path: "/some/file".into(),
            open_options: Default::default(),
        });

        from_layer
            .send(LocalMessage {
                message_id: 0,
                inner: LayerToProxyMessage::File(file_request.clone()),
            })
            .await
            .unwrap();

        assert_eq!(
            next_proxy_msg(&to_proxy, &from_proxy).await,
            ClientMessage::FileRequest(file_request)
        );

        drop(to_proxy);

        // We should get a reconnect.

        let (to_proxy, from_proxy) = conn_rx.recv().await.unwrap();
        switch_protocol_version(&to_proxy, &from_proxy).await;

        assert!(matches!(
            to_layer.try_next().await,
            Ok(Some(LocalMessage {
                message_id: 0,
                inner: ProxyToLayerMessage::File(FileResponse::Open(Err(ResponseError::RemoteIO(
                    RemoteIOError {
                        raw_os_error: None,
                        kind: ErrorKindInternal::Unknown(error_msg)
                    }
                ))))
            })) if error_msg == "connection with mirrord-agent was lost"
        ));
    }

    /// Verifies that closes around a reconnect get the right answers.
    ///
    /// The files proxy forgets the protocol version when the connection is lost, and learns it
    /// again from the new agent's [`DaemonMessage::SwitchProtocolVersionResponse`]. A close in
    /// between would be answered locally while the agent answers it as well. That can't happen:
    ///
    /// 1. A close of a file opened before the reconnect is answered with an error, and the new
    ///    agent never sees it.
    /// 2. Requests of the layer wait until the new agent answers the version switch. Through the
    ///    operator, a reply to a request can overtake that answer, so a request sent earlier could
    ///    open a file whose close reaches the files proxy before it knows the version.
    #[tokio::test]
    #[rstest::rstest]
    async fn close_around_reconnect() {
        let ReconnectTestSetup {
            mut conn_rx,
            mut from_layer,
            mut to_layer,
            ..
        } = setup_reconnect_test(Duration::ZERO).await;

        let (to_proxy, from_proxy) = conn_rx.recv().await.unwrap();
        switch_protocol_version(&to_proxy, &from_proxy).await;

        let open = FileRequest::Open(OpenFileRequest {
            path: "/some/file".into(),
            open_options: Default::default(),
        });
        from_layer
            .send(LocalMessage {
                message_id: 0,
                inner: LayerToProxyMessage::File(open.clone()),
            })
            .await
            .unwrap();
        assert_eq!(
            next_proxy_msg(&to_proxy, &from_proxy).await,
            ClientMessage::FileRequest(open.clone()),
        );
        to_proxy
            .send(DaemonMessage::File(FileResponse::Open(Ok(
                OpenFileResponse { fd: 0 },
            ))))
            .await
            .unwrap();
        assert!(matches!(
            to_layer.try_next().await,
            Ok(Some(LocalMessage {
                message_id: 0,
                inner: ProxyToLayerMessage::File(FileResponse::Open(Ok(OpenFileResponse {
                    fd: 0
                }))),
            }))
        ));

        drop(to_proxy);
        let (to_proxy, from_proxy) = conn_rx.recv().await.unwrap();

        // While the version switch is unanswered, the layer closes a file of the lost agent and
        // opens a file through the new one. Both requests wait for the answer.
        from_layer
            .send(LocalMessage {
                message_id: 1,
                inner: LayerToProxyMessage::File(FileRequest::Close(CloseFileRequest { fd: 0 })),
            })
            .await
            .unwrap();
        assert_eq!(
            next_proxy_msg(&to_proxy, &from_proxy).await,
            ClientMessage::SwitchProtocolVersion(VERSION.clone()),
        );
        from_layer
            .send(LocalMessage {
                message_id: 2,
                inner: LayerToProxyMessage::File(open.clone()),
            })
            .await
            .unwrap();
        tokio::time::timeout(
            Duration::from_millis(500),
            next_proxy_msg(&to_proxy, &from_proxy),
        )
        .await
        .expect_err("a request reached the agent before it answered the version switch");
        to_proxy
            .send(DaemonMessage::SwitchProtocolVersionResponse(
                VERSION.clone(),
            ))
            .await
            .unwrap();

        // The close of the lost agent's file is answered with an error, and never reaches the
        // new agent: the next request it gets is the open.
        assert!(matches!(
            to_layer.try_next().await,
            Ok(Some(LocalMessage {
                message_id: 1,
                inner: ProxyToLayerMessage::File(FileResponse::Close(Err(..))),
            }))
        ));
        assert_eq!(
            next_proxy_msg(&to_proxy, &from_proxy).await,
            ClientMessage::FileRequest(open),
        );
        to_proxy
            .send(DaemonMessage::File(FileResponse::Open(Ok(
                OpenFileResponse { fd: 0 },
            ))))
            .await
            .unwrap();
        // The fds of the lost agent stay invalid, so the new agent's fds are shifted past them.
        assert!(matches!(
            to_layer.try_next().await,
            Ok(Some(LocalMessage {
                message_id: 2,
                inner: ProxyToLayerMessage::File(FileResponse::Open(Ok(OpenFileResponse {
                    fd: 1
                }))),
            }))
        ));

        // The answer the layer gets is the agent's, not one made up by the files proxy.
        from_layer
            .send(LocalMessage {
                message_id: 3,
                inner: LayerToProxyMessage::File(FileRequest::Close(CloseFileRequest { fd: 1 })),
            })
            .await
            .unwrap();
        assert_eq!(
            next_proxy_msg(&to_proxy, &from_proxy).await,
            ClientMessage::FileRequest(FileRequest::Close(CloseFileRequest { fd: 0 })),
        );
        let close_error = ResponseError::RemoteIO(RemoteIOError {
            raw_os_error: Some(28),
            kind: ErrorKindInternal::StorageFull,
        });
        to_proxy
            .send(DaemonMessage::File(FileResponse::Close(Err(
                close_error.clone()
            ))))
            .await
            .unwrap();
        match to_layer.try_next().await {
            Ok(Some(LocalMessage {
                message_id: 3,
                inner: ProxyToLayerMessage::File(FileResponse::Close(Err(error))),
            })) => assert_eq!(error, close_error),
            other => panic!("unexpected local message from the proxy: {other:?}"),
        }
    }

    /// Verifies that [`IntProxy`] reconnects correctly while waiting for a response to a
    /// [`ClientMessage::TcpOutgoing`].
    #[tokio::test]
    #[rstest::rstest]
    async fn reconnect_during_outgoing() {
        let ReconnectTestSetup {
            mut conn_rx,
            // Keep the connection so intproxy doesn't exit
            mut from_layer,
            mut to_layer,
            ..
        } = setup_reconnect_test(Duration::ZERO).await;

        let (to_proxy, from_proxy) = conn_rx.recv().await.unwrap();

        switch_protocol_version(&to_proxy, &from_proxy).await;

        let socket_addr = SocketAddress::Ip("8.0.0.85:69".parse().unwrap());

        from_layer
            .send(LocalMessage {
                message_id: 0,
                inner: LayerToProxyMessage::Outgoing(OutgoingRequest::Connect(
                    OutgoingConnectRequest {
                        remote_address: socket_addr.clone(),
                        protocol: NetProtocol::Stream,
                        metadata: OutgoingConnectRequestMetadata::default(),
                    },
                )),
            })
            .await
            .unwrap();

        assert!(matches!(
            next_proxy_msg(&to_proxy, &from_proxy).await,
            ClientMessage::TcpOutgoing(LayerTcpOutgoing::ConnectV2(LayerConnectV2 {
                remote_address,
                ..
            })) if remote_address == socket_addr
        ));

        // With non blocking TCP connection, intproxy responds right away.
        assert!(matches!(
            to_layer.try_next().await,
            Ok(Some(LocalMessage {
                message_id: 0,
                inner: ProxyToLayerMessage::Outgoing(OutgoingResponse::Connect(Ok(
                    OutgoingConnectResponse {
                        in_cluster_address: None,
                        ..
                    }
                )))
            }))
        ));

        drop(to_proxy);

        // We should get a reconnect.

        let (to_proxy, from_proxy) = conn_rx.recv().await.unwrap();
        switch_protocol_version(&to_proxy, &from_proxy).await;

        assert!(matches!(
            to_layer.try_next().await,
            Ok(Some(LocalMessage {
                message_id: 0,
                inner: ProxyToLayerMessage::Outgoing(OutgoingResponse::Connect(Err(
                    ResponseError::RemoteIO(RemoteIOError {
                        raw_os_error: None,
                        kind: ErrorKindInternal::Unknown(error_msg)
                    })
                )))
            })) if error_msg == "connection with mirrord-agent was lost"
        ));
    }

    /// Verifies that [`IntProxy`] reconnects correctly while waiting for dns response
    #[tokio::test]
    #[rstest::rstest]
    async fn reconnect_during_dns() {
        let ReconnectTestSetup {
            mut conn_rx,
            // Keep the connection so intproxy doesn't exit
            mut from_layer,
            mut to_layer,
            ..
        } = setup_reconnect_test(Duration::ZERO).await;

        let (to_proxy, from_proxy) = conn_rx.recv().await.unwrap();

        switch_protocol_version(&to_proxy, &from_proxy).await;

        let request = GetAddrInfoRequestV2 {
            node: "hello".into(),
            service_port: 4000,
            family: AddressFamily::Ipv4Only,
            socktype: SockType::Stream,
            flags: 0,
            protocol: 0,
        };

        from_layer
            .send(LocalMessage {
                message_id: 0,
                inner: LayerToProxyMessage::GetAddrInfo(request.clone()),
            })
            .await
            .unwrap();

        assert_eq!(
            next_proxy_msg(&to_proxy, &from_proxy).await,
            ClientMessage::GetAddrInfoRequestV2(request)
        );

        drop(to_proxy);

        let (to_proxy, from_proxy) = conn_rx.recv().await.unwrap();
        switch_protocol_version(&to_proxy, &from_proxy).await;

        assert!(matches!(
            to_layer.try_next().await,
            Ok(Some(LocalMessage {
                message_id: 0,
                inner: ProxyToLayerMessage::GetAddrInfo(GetAddrInfoResponse(Err(
                    ResponseError::RemoteIO(RemoteIOError {
                        raw_os_error: None,
                        kind: ErrorKindInternal::Unknown(error_msg)
                    })
                )))
            })) if error_msg == "connection with mirrord-agent was lost"
        ));
    }

    /// Verifies that [`IntProxy`] reconnects correctly while it was serving a stolen request
    #[tokio::test]
    #[rstest::rstest]
    async fn reconnect_during_http(#[values(true, false)] drop_during_response: bool) {
        let ReconnectTestSetup {
            mut conn_rx,
            // Keep the connection so intproxy doesn't exit
            mut from_layer,
            mut to_layer,
            ..
        } = setup_reconnect_test(Duration::ZERO).await;

        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();

        let (to_proxy, from_proxy) = conn_rx.recv().await.unwrap();

        switch_protocol_version(&to_proxy, &from_proxy).await;

        from_layer
            .send(LocalMessage {
                message_id: 0,
                inner: LayerToProxyMessage::Incoming(IncomingRequest::PortSubscribe(
                    PortSubscribe {
                        listening_on: addr.into(),
                        subscription: PortSubscription::Steal(StealType::All(80)),
                    },
                )),
            })
            .await
            .unwrap();

        assert_eq!(
            next_proxy_msg(&to_proxy, &from_proxy).await,
            ClientMessage::TcpSteal(LayerTcpSteal::PortSubscribe(StealType::All(80)))
        );

        to_proxy
            .send(DaemonMessage::TcpSteal(DaemonTcp::SubscribeResult(Ok(80))))
            .await
            .unwrap();

        assert!(matches!(
            to_layer.try_next().await,
            Ok(Some(LocalMessage {
                message_id: 0,
                inner: ProxyToLayerMessage::Incoming(
                    mirrord_intproxy_protocol::IncomingResponse::PortSubscribe(Ok(()))
                )
            }))
        ));

        let mut headers = HeaderMap::new();
        headers.insert("content-length", "hello".len().into());

        to_proxy
            .send(DaemonMessage::TcpSteal(DaemonTcp::HttpRequestChunked(
                ChunkedRequest::StartV2(ChunkedRequestStartV2 {
                    connection_id: 0,
                    request_id: 0,
                    request: InternalHttpRequest {
                        method: Method::GET,
                        uri: Uri::from_static("/test/"),
                        headers: headers.clone(),
                        version: Version::HTTP_10,
                        body: InternalHttpBodyNew {
                            frames: vec![InternalHttpBodyFrame::Data("he".into())],
                            is_last: false,
                        },
                    },
                    metadata: HttpRequestMetadata::V1 {
                        source: "1.2.3.4:58239".parse().unwrap(),
                        destination: "1.1.1.1:80".parse().unwrap(),
                    },
                    transport: IncomingTrafficTransportType::Tcp,
                }),
            )))
            .await
            .unwrap();

        let (mut conn, _) = server.accept().await.unwrap();

        const EXPECTED_REQUEST: &[u8] = b"GET /test/ HTTP/1.0\r\ncontent-length: 5\r\n\r\nhello";

        if drop_during_response {
            to_proxy
                .send(DaemonMessage::TcpSteal(DaemonTcp::HttpRequestChunked(
                    ChunkedRequest::Body(ChunkedRequestBodyV1 {
                        frames: vec![InternalHttpBodyFrame::Data("llo".into())],
                        is_last: true,
                        connection_id: 0,
                        request_id: 0,
                    }),
                )))
                .await
                .unwrap();

            let mut buf = [0u8; EXPECTED_REQUEST.len()];
            conn.read_exact(&mut buf).await.unwrap();
            assert_eq!(buf, EXPECTED_REQUEST);

            conn.write_all(b"HTTP/1.0 200 OK\r\ncontent-length: 5\r\n\r\nwo")
                .await
                .unwrap();

            assert_eq!(
                next_proxy_msg(&to_proxy, &from_proxy).await,
                ClientMessage::TcpSteal(LayerTcpSteal::HttpResponseChunked(
                    mirrord_protocol::tcp::ChunkedResponse::Start(HttpResponse {
                        port: 80,
                        connection_id: 0,
                        request_id: 0,
                        internal_response: InternalHttpResponse {
                            status: StatusCode::OK,
                            version: Version::HTTP_10,
                            headers: headers.clone(),
                            body: vec![InternalHttpBodyFrame::Data("wo".into())]
                        }
                    })
                ))
            );
        }

        drop(to_proxy);

        // Assert intproxy closes the connection.
        //
        // `read_to_end` reads until EOF, which is the *graceful*
        // termination of TCP connection by peer (a.k.a intproxy).
        // Note that the connection may terminate before we're able to
        // read the entire request (and often before we're able to
        // read a single byte), so we're only checking whatever we
        // *do* manage to receive. In any case all we care about here
        // is whether the intproxy closes the connection gracefully or
        // not.

        let mut buf = vec![];
        let read_bytes = conn.read_to_end(&mut buf).await.unwrap();
        if drop_during_response {
            // We've already responded, intproxy is (was) waiting for
            // the rest of the response so we have nothing to receive.
            // We should just wait for it to close the connection
            // immediately.
            assert_eq!(read_bytes, 0);
        } else {
            assert_eq!(
                buf.get(..read_bytes).unwrap(),
                EXPECTED_REQUEST.get(..read_bytes).unwrap()
            );
        }

        let (to_proxy, from_proxy) = conn_rx.recv().await.unwrap();
        switch_protocol_version(&to_proxy, &from_proxy).await;

        assert_eq!(
            next_proxy_msg(&to_proxy, &from_proxy).await,
            ClientMessage::TcpSteal(LayerTcpSteal::PortSubscribe(StealType::All(80)))
        );

        to_proxy
            .send(DaemonMessage::TcpSteal(DaemonTcp::SubscribeResult(Ok(80))))
            .await
            .unwrap();

        assert!(matches!(
            to_layer.try_next().await,
            Ok(Some(LocalMessage {
                message_id: 0,
                inner: ProxyToLayerMessage::Incoming(
                    mirrord_intproxy_protocol::IncomingResponse::PortSubscribe(Ok(()))
                )
            }))
        ));
    }
}
