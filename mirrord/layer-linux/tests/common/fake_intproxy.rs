//! A fake intproxy, which speaks the protocol between the layer and the intproxy itself, so that
//! the tests control what each request gets. With the real intproxy and a fake agent, the real
//! intproxy would decide some of the answers.
//!
//! The fake serves any number of sessions, each on a connection of its own, on a thread with its
//! own runtime. It answers `NewSession` itself, the file requests with a
//! [remote filesystem](RemoteFs), and the outgoing and incoming requests with a
//! [remote network](RemoteNet). All its sessions share the remote filesystem and the remote
//! network. As the supervisor does, the fake reads the requests and writes the responses
//! independently, and it answers the file requests concurrently, on the blocking pool.

use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};

use futures::{SinkExt, StreamExt};
use mirrord_intproxy_protocol::{
    IncomingRequest, IncomingResponse, LayerId, LayerToProxyMessage, LocalMessage, MessageId,
    OutgoingRequest, OutgoingResponse, ProxyToLayerMessage,
    codec::{AsyncDecoder, AsyncEncoder},
};
use mirrord_protocol::FileRequest;
use tempfile::TempDir;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{mpsc, watch},
};

use super::{
    remote_fs::RemoteFs,
    remote_net::{NetHooks, NetRequest, RemoteNet},
};

/// A running fake intproxy whose remote is on the local machine: a filesystem in a local directory,
/// and a network of local sockets. It stops when it's dropped.
pub struct LocalIntProxy {
    address: SocketAddr,

    /// The sender whose drop stops the fake, which then closes the connection of every session.
    _stop_tx: watch::Sender<()>,

    remote_fs: Arc<RemoteFs>,

    /// The directory that holds the remote filesystem, removed when the fake is dropped.
    _remote_dir: TempDir,
}

impl LocalIntProxy {
    /// Starts a fake whose remote network has the default hooks.
    pub fn start() -> Self {
        Self::with_net_hooks(NetHooks::default())
    }

    /// Starts a fake whose remote network has the given hooks.
    pub fn with_net_hooks(hooks: NetHooks) -> Self {
        let remote_dir = tempfile::tempdir().expect("create the remote filesystem's directory");
        let remote_fs =
            Arc::new(RemoteFs::new(remote_dir.path()).expect("create the remote filesystem"));
        let remote_net = Arc::new(RemoteNet::new(hooks));
        // The id of the next session.
        let next_layer_id = Arc::new(AtomicU64::new(1));
        let (stop_tx, stop_rx) = watch::channel(());
        let (address_tx, address_rx) = std::sync::mpsc::channel();

        let remote_fs_clone = remote_fs.clone();
        thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                address_tx.send(listener.local_addr().unwrap()).unwrap();

                let mut stopped = stop_rx.clone();
                loop {
                    tokio::select! {
                        accepted = listener.accept() => {
                            let (stream, _) = accepted.unwrap();
                            // The real intproxy sets `TCP_NODELAY` too, so that small responses
                            // aren't delayed.
                            stream.set_nodelay(true).unwrap();
                            tokio::spawn(serve_session(
                                stream,
                                next_layer_id.clone(),
                                remote_fs_clone.clone(),
                                remote_net.clone(),
                                stop_rx.clone(),
                            ));
                        }
                        // The sender is dropped with the `LocalIntProxy`.
                        Err(_) = stopped.changed() => return,
                    }
                }
            });
        });

        Self {
            address: address_rx.recv().unwrap(),
            _stop_tx: stop_tx,
            remote_fs,
            _remote_dir: remote_dir,
        }
    }

    /// The address that the wrapper connects to, in `MIRRORD_LAYER_INTPROXY_ADDR`.
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    pub fn remote_fs(&self) -> &RemoteFs {
        &self.remote_fs
    }

    /// The local directory that stands for the remote `/remote`, which the test programs read
    /// and write directly.
    pub fn backing(&self) -> PathBuf {
        self.remote_fs.root().join("remote")
    }
}

type Response = LocalMessage<ProxyToLayerMessage>;

/// Serves one session until the layer closes the connection, or the fake stops. `next_layer_id`
/// holds the id that the next session gets.
async fn serve_session(
    stream: TcpStream,
    next_layer_id: Arc<AtomicU64>,
    remote_fs: Arc<RemoteFs>,
    remote_net: Arc<RemoteNet>,
    mut stop_rx: watch::Receiver<()>,
) {
    let (reader, writer) = stream.into_split();
    let mut decoder = AsyncDecoder::<LocalMessage<LayerToProxyMessage>, _>::new(reader);
    // The handlers send their responses to the writer's task through the channel.
    let (response_tx, mut response_rx) = mpsc::unbounded_channel::<Response>();
    let mut writer = tokio::spawn(async move {
        let mut encoder = AsyncEncoder::<Response, _>::new(writer);
        while let Some(response) = response_rx.recv().await {
            if encoder.send(response).await.is_err() {
                return;
            }
        }
    });

    loop {
        let message = tokio::select! {
            message = decoder.next() => message,
            _ = &mut writer => break,
            // The sender is dropped with the `LocalIntProxy`, and never sends.
            _ = stop_rx.changed() => break,
        };
        let Some(Ok(LocalMessage { message_id, inner })) = message else {
            break;
        };

        match inner {
            LayerToProxyMessage::NewSession(..) => {
                let layer_id = LayerId(next_layer_id.fetch_add(1, Ordering::Relaxed));
                let _ = response_tx.send(LocalMessage {
                    message_id,
                    inner: ProxyToLayerMessage::NewSession(layer_id),
                });
            }
            LayerToProxyMessage::File(request) => {
                // Closing is cheap, so the fake closes inline, which keeps the order of a close
                // and the requests that follow it.
                if matches!(request, FileRequest::Close(..) | FileRequest::CloseDir(..)) {
                    remote_fs.execute(request);
                    continue;
                }
                let remote_fs = remote_fs.clone();
                let response_tx = response_tx.clone();
                tokio::task::spawn_blocking(move || {
                    if let Some(response) = remote_fs.execute(request) {
                        let _ = response_tx.send(LocalMessage {
                            message_id,
                            inner: ProxyToLayerMessage::File(response),
                        });
                    }
                });
            }
            LayerToProxyMessage::Outgoing(OutgoingRequest::Close(request)) => {
                remote_net.close(request.conn_id);
            }
            LayerToProxyMessage::Outgoing(OutgoingRequest::Connect(request)) => {
                let remote_net = remote_net.clone();
                respond_later(&response_tx, message_id, Some(Duration::ZERO), async move {
                    ProxyToLayerMessage::Outgoing(OutgoingResponse::Connect(
                        remote_net.connect(request).await,
                    ))
                });
            }
            LayerToProxyMessage::Outgoing(OutgoingRequest::ConnMetadata(request)) => {
                let remote_net = remote_net.clone();
                respond_later(&response_tx, message_id, Some(Duration::ZERO), async move {
                    ProxyToLayerMessage::Outgoing(OutgoingResponse::ConnMetadata(
                        remote_net.metadata(request.conn_id),
                    ))
                });
            }
            LayerToProxyMessage::Incoming(IncomingRequest::PortSubscribe(request)) => {
                remote_net.subscribe(&request);
                let remote_net = remote_net.clone();
                respond_later(&response_tx, message_id, Some(Duration::ZERO), async move {
                    ProxyToLayerMessage::Incoming(IncomingResponse::PortSubscribe(
                        remote_net.confirm_subscription(&request),
                    ))
                });
            }
            LayerToProxyMessage::Incoming(IncomingRequest::PortUnsubscribe(request)) => {
                remote_net.unsubscribe(request);
            }
            LayerToProxyMessage::Incoming(IncomingRequest::ConnMetadata(request)) => {
                let remote_net = remote_net.clone();
                respond_later(
                    &response_tx,
                    message_id,
                    remote_net.hooks().delay(NetRequest::IncomingMetadata),
                    async move {
                        ProxyToLayerMessage::Incoming(IncomingResponse::ConnMetadata(
                            remote_net.incoming_metadata(&request),
                        ))
                    },
                );
            }
            other => panic!("the fake intproxy got an unexpected request: {other:?}"),
        }
    }

    writer.abort();
}

/// Sends the response that `response` produces after `delay`. The response waits in a task of its
/// own, so that the requests that follow aren't delayed. A `delay` of [`None`] means that the
/// request is never answered, so the function sends nothing.
fn respond_later(
    response_tx: &mpsc::UnboundedSender<Response>,
    message_id: MessageId,
    delay: Option<Duration>,
    response: impl Future<Output = ProxyToLayerMessage> + Send + 'static,
) {
    let Some(delay) = delay else {
        return;
    };
    let response_tx = response_tx.clone();
    tokio::spawn(async move {
        tokio::time::sleep(delay).await;
        let inner = response.await;
        let _ = response_tx.send(LocalMessage { message_id, inner });
    });
}
