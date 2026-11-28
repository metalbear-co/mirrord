//! The supervisor's client of the intproxy.
//!
//! The client speaks the same protocol as the `LD_PRELOAD` layer, but over a single connection
//! for all the program's processes, and the handlers of every syscall share this connection. The
//! client starts one session, with the program's [`ProcessInfo`], so the intproxy kills the
//! program when the intproxy shuts down.
//!
//! A caller may give up waiting for a response by dropping its future, for example when a deadline
//! passes ([`ProxyClient::request_with_deadline`]). Then:
//!
//! - a request that the connection hasn't sent yet is never sent, and the client drops its message
//!   right away, rather than when the connection takes the request from the queue (see
//!   [`QueuedMessage`]);
//! - the request's pending entry is removed immediately (see [`Waiter`]);
//! - the client releases the remote resources of a response that comes anyway: it closes the
//!   remote file of a late `Open` or `FdOpenDir`, and the outgoing connection of a late `Connect`
//!   (see [`release_late`]). Otherwise, an `open` that timed out would leak its remote file. The
//!   late success of a `PortSubscribe` carries no port, so the client can't tell which
//!   subscription to undo, and the caller that gave up undoes the subscription itself (see
//!   [`super::net`]).

use std::{
    collections::HashMap,
    fmt, io,
    net::TcpStream as StdTcpStream,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};

use anyhow::{anyhow, bail};
use futures::{SinkExt, StreamExt};
use mirrord_intproxy_protocol::{
    IsLayerRequest, IsLayerRequestWithResponse, LayerId, LayerToProxyMessage, LocalMessage,
    MessageId, NewSessionRequest, OutgoingConnCloseRequest, OutgoingResponse, ProcessInfo,
    ProxyToLayerMessage,
    codec::{AsyncDecoder, AsyncEncoder},
};
use mirrord_protocol::{
    FileResponse, RemoteIOError, RemoteResult, ResponseError,
    file::{CloseDirRequest, CloseFileRequest, OpenDirResponse, OpenFileResponse},
};
use nix::errno::Errno;
use tokio::{
    net::{
        TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::{mpsc, oneshot},
};

use super::{CallError, CallResult};

#[cfg(test)]
mod tests;

/// Why a request to the intproxy failed.
#[derive(Debug, thiserror::Error)]
pub enum ProxyError {
    /// The connection to the intproxy is gone.
    #[error("the connection to the intproxy is closed")]
    ConnectionClosed,

    /// The intproxy sent a response of another type than the request's.
    #[error("unexpected response from the intproxy: {0:?}")]
    UnexpectedResponse(Box<ProxyToLayerMessage>),

    /// No response came before the deadline. The remote may still execute the request.
    #[error("the intproxy request timed out")]
    TimedOut,
}

/// The default deadline of the intproxy requests that the supervisor makes for the program, see
/// [`ProxyClient::request_in_time`].
pub const DEFAULT_REMOTE_TIMEOUT: Duration = Duration::from_secs(60);

/// What a file request operates on, which decides the errno of a `NotFound` error, see
/// [`Self::errno`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileTarget {
    /// Paths, for [`super::files`], including the remote files that `files` opens itself. A
    /// `NotFound` error becomes `ENOENT`.
    Path,

    /// The remote files of dummies, for [`super::remote`]. A `NotFound` error becomes `EBADF`.
    Descriptor,
}

impl FileTarget {
    /// Maps a remote file error to the errno that the program gets.
    pub fn errno(self, error: &ResponseError) -> i32 {
        match error {
            ResponseError::RemoteIO(RemoteIOError {
                raw_os_error: Some(errno),
                ..
            }) => *errno,
            ResponseError::NotFound(..) => match self {
                Self::Path => libc::ENOENT,
                Self::Descriptor => libc::EBADF,
            },
            ResponseError::NotDirectory(..) => libc::ENOTDIR,
            ResponseError::NotFile(..) => libc::EISDIR,
            ResponseError::NotImplemented => libc::ENOSYS,
            ResponseError::Forbidden { .. } | ResponseError::ForbiddenWithReason { .. } => {
                libc::EACCES
            }
            _ => libc::EIO,
        }
    }
}

/// Where the response to a request goes, see [`ProxyClient::request`].
type Responder = oneshot::Sender<ProxyToLayerMessage>;

/// The message of a request until the connection sends it. A [`Waiter`] that gives up takes the
/// message, so that the queue doesn't keep the message of a request that is never sent, like the
/// data of a remote file's write, while the intproxy isn't reading.
#[derive(Clone)]
struct QueuedMessage(Arc<Mutex<Option<LayerToProxyMessage>>>);

impl QueuedMessage {
    fn new(message: LayerToProxyMessage) -> Self {
        Self(Arc::new(Mutex::new(Some(message))))
    }

    /// Takes the message, unless the connection or the request's [`Waiter`] took it.
    fn take(&self) -> Option<LayerToProxyMessage> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

/// A request in the queue of the connection.
struct Request {
    message_id: MessageId,

    message: QueuedMessage,

    /// Where the response goes, [`None`] for a request without a response.
    responder: Option<Responder>,
}

/// The requests that the connection sent, and that wait for a response, by message id. The
/// [`ProxyClient`]s remove the entries that nobody waits for anymore, and the [`ProxyConnection`]
/// removes the answered ones.
#[derive(Default)]
struct Pending {
    responders: Mutex<HashMap<MessageId, Responder>>,

    /// The message id of the last request. The clients take the ids of their requests from this
    /// counter, so that a [`Waiter`] that gives up knows which entry to remove. The handshake has
    /// the id 0.
    last_id: AtomicU64,
}

impl Pending {
    fn lock(&self) -> MutexGuard<'_, HashMap<MessageId, Responder>> {
        self.responders
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The message id of a new request.
    fn next_id(&self) -> MessageId {
        self.last_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Registers a request that the connection is about to send. Returns `false`, and registers
    /// nothing, when the request's waiter already gave up. The connection must then not send the
    /// request.
    ///
    /// The method checks the receiver while it holds the lock. A waiter closes its receiver before
    /// it removes its entry, so either this method sees the receiver closed, or the waiter finds
    /// the entry and removes it.
    fn register(&self, message_id: MessageId, responder: Responder) -> bool {
        let mut pending = self.lock();
        if responder.is_closed() {
            return false;
        }
        pending.insert(message_id, responder);

        true
    }
}

/// Waits for the response to a request. When it's dropped before the response comes, because its
/// caller gave up, it removes the request's pending entry.
struct Waiter<'a> {
    pending: &'a Pending,

    /// ProxyClient --requests that release late responses--> ProxyConnection
    request_tx: &'a mpsc::UnboundedSender<Request>,

    /// The message id of the request.
    message_id: MessageId,

    /// The request's message, until the connection sends it.
    message: QueuedMessage,

    /// ProxyConnection --the response to the request--> Waiter
    response_rx: oneshot::Receiver<ProxyToLayerMessage>,
}

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        self.message.take();

        // The receiver is closed before the entry is removed, see `Pending::register`.
        self.response_rx.close();

        // A response may have come after the caller last polled the wait. The connection has
        // already removed the pending entry of such a response, so the waiter must release the
        // response's remote resources itself. When the caller took the response, `try_recv` finds
        // nothing.
        if let Ok(response) = self.response_rx.try_recv()
            && let Some(release) = release_late(response)
        {
            let request = Request {
                message_id: self.pending.next_id(),
                message: QueuedMessage::new(release),
                responder: None,
            };
            let _ = self.request_tx.send(request);
        }

        self.pending.lock().remove(&self.message_id);
    }
}

/// Sends requests to the intproxy, through the [`ProxyConnection`]. It's cheap to clone, and works
/// from any thread.
#[derive(Clone)]
pub struct ProxyClient {
    /// ProxyClient --requests--> ProxyConnection
    request_tx: mpsc::UnboundedSender<Request>,

    pending: Arc<Pending>,

    /// The deadline of the requests that the supervisor makes for the program, see
    /// [`Self::request_in_time`].
    timeout: Duration,
}

impl ProxyClient {
    /// Creates the client and its connection. The connection sends the queued requests once it
    /// runs, see [`ProxyConnection::spawn`].
    ///
    /// * `timeout` - the deadline of [`Self::request_in_time`].
    pub fn new(stream: StdTcpStream, timeout: Duration) -> (Self, ProxyConnection) {
        let (request_tx, request_rx) = mpsc::unbounded_channel();
        let pending = Arc::<Pending>::default();

        (
            Self {
                request_tx,
                pending: pending.clone(),
                timeout,
            },
            ProxyConnection {
                stream,
                request_rx,
                pending,
            },
        )
    }

    /// Sends a request, and waits for its response.
    ///
    /// It has no deadline: a caller gives up by dropping the future, see also
    /// [`Self::request_with_deadline`].
    pub async fn request<R>(&self, request: R) -> Result<R::Response, ProxyError>
    where
        R: IsLayerRequestWithResponse,
    {
        let (response_tx, response_rx) = oneshot::channel();
        let message_id = self.pending.next_id();
        let message = QueuedMessage::new(request.wrap());
        self.request_tx
            .send(Request {
                message_id,
                message: message.clone(),
                responder: Some(response_tx),
            })
            .map_err(|_| ProxyError::ConnectionClosed)?;

        let mut waiter = Waiter {
            pending: &self.pending,
            request_tx: &self.request_tx,
            message_id,
            message,
            response_rx,
        };
        let response = (&mut waiter.response_rx)
            .await
            .map_err(|_| ProxyError::ConnectionClosed)?;

        R::try_unwrap_response(response)
            .map_err(|response| ProxyError::UnexpectedResponse(Box::new(response)))
    }

    /// Sends a request like [`Self::request`], and fails with [`ProxyError::TimedOut`] once
    /// `deadline` passes.
    ///
    /// The client then abandons the request: it doesn't send a request that is still queued, and
    /// it releases the request's late response, see the module's docs. The remote may still
    /// execute the request.
    pub async fn request_with_deadline<R>(
        &self,
        request: R,
        deadline: tokio::time::Instant,
    ) -> Result<R::Response, ProxyError>
    where
        R: IsLayerRequestWithResponse,
    {
        tokio::time::timeout_at(deadline, self.request(request))
            .await
            .unwrap_or(Err(ProxyError::TimedOut))
    }

    /// Sends a request for the program, with the deadline from [`Self::new`], counted from the
    /// first poll. Every request that a syscall waits for has a deadline, so that a remote that
    /// never answers doesn't block the program forever.
    pub async fn request_in_time<R>(&self, request: R) -> Result<R::Response, ProxyError>
    where
        R: IsLayerRequestWithResponse,
    {
        let deadline = tokio::time::Instant::now() + self.timeout;

        self.request_with_deadline(request, deadline).await
    }

    /// Sends a file request for the program, see [`Self::request_in_time`]. A remote error becomes
    /// the errno that the program gets ([`FileTarget::errno`]), and a timeout or a lost connection
    /// becomes `EIO`, as on a hard NFS mount whose server is gone. When the connection is lost,
    /// the supervisor terminates the program anyway.
    ///
    /// A path request that the remote leaves to the local filesystem fails with
    /// [`CallError::LeftLocal`].
    pub async fn file_request<R, T>(&self, request: R, target: FileTarget) -> CallResult<T>
    where
        R: IsLayerRequestWithResponse<Response = RemoteResult<T>> + fmt::Debug,
    {
        tracing::trace!(?request, "remote file request");

        match self.request_in_time(request).await {
            Ok(Ok(response)) => Ok(response),
            Ok(Err(error @ (ResponseError::OpenLocal | ResponseError::NotImplemented)))
                if target == FileTarget::Path =>
            {
                tracing::debug!(%error, "the remote left a file request to the local filesystem");
                Err(CallError::LeftLocal(Box::new(error)))
            }
            Ok(Err(error)) => {
                tracing::debug!(%error, "remote file request failed");
                Err(io::Error::from_raw_os_error(target.errno(&error)).into())
            }
            Err(error) => {
                tracing::warn!(%error, "intproxy file request failed");
                Err(Errno::EIO.into())
            }
        }
    }

    /// Sends a request that has no response.
    pub fn notify<R: IsLayerRequest>(&self, request: R) {
        // The send fails only when the connection is closed, and the supervisor then terminates
        // the program anyway.
        let request = Request {
            message_id: self.pending.next_id(),
            message: QueuedMessage::new(request.wrap()),
            responder: None,
        };
        let _ = self.request_tx.send(request);
    }
}

/// Returns the request that releases the resources of a response that nobody waits for anymore,
/// if it has any.
fn release_late(response: ProxyToLayerMessage) -> Option<LayerToProxyMessage> {
    match response {
        ProxyToLayerMessage::File(FileResponse::Open(Ok(OpenFileResponse { fd }))) => {
            Some(CloseFileRequest { fd }.wrap())
        }
        ProxyToLayerMessage::File(FileResponse::OpenDir(Ok(OpenDirResponse { fd }))) => {
            Some(CloseDirRequest { remote_fd: fd }.wrap())
        }
        ProxyToLayerMessage::Outgoing(OutgoingResponse::Connect(Ok(response))) => Some(
            OutgoingConnCloseRequest {
                conn_id: response.connection_id,
            }
            .wrap(),
        ),
        _ => None,
    }
}

/// The connection to the intproxy, which sends the requests of the [`ProxyClient`]s and routes the
/// responses back to them.
pub struct ProxyConnection {
    stream: StdTcpStream,

    /// ProxyClient --requests--> ProxyConnection
    request_rx: mpsc::UnboundedReceiver<Request>,

    pending: Arc<Pending>,
}

impl ProxyConnection {
    /// Starts the program's session in the intproxy, and then runs the connection on a thread of
    /// its own, with its own runtime. So a handler that keeps the supervisor's runtime thread busy
    /// doesn't stall the connection. The requests wait until the session has started, and fail
    /// once the connection ends. The caller must wait for the start with [`SessionStart::wait`],
    /// so that the program never runs without a session.
    ///
    /// `on_exit` runs on the connection's thread when the connection ends: with `Ok` when every
    /// [`ProxyClient`] was dropped, and with the error when the connection was lost.
    pub fn spawn(
        self,
        process_info: ProcessInfo,
        on_exit: impl FnOnce(anyhow::Result<()>) + Send + 'static,
    ) -> io::Result<SessionStart> {
        // connection --the result of the session's start--> SessionStart
        let (started_tx, started_rx) = oneshot::channel();

        thread::Builder::new()
            .name("intproxy".to_owned())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_io()
                    .enable_time()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = started_tx.send(Err(error.into()));
                        return;
                    }
                };

                runtime.block_on(async move {
                    let session = match self.start_session(process_info).await {
                        Ok(session) => {
                            let _ = started_tx.send(Ok(()));
                            session
                        }
                        Err(error) => {
                            let _ = started_tx.send(Err(error));
                            return;
                        }
                    };

                    let result = session.run().await;
                    if let Err(error) = &result {
                        tracing::error!(
                            error = %format_args!("{error:#}"),
                            "the intproxy connection failed"
                        );
                    }
                    on_exit(result);
                });
            })?;

        Ok(SessionStart { started_rx })
    }

    /// Sends the `NewSession` request, and waits for its response.
    async fn start_session(self, process_info: ProcessInfo) -> anyhow::Result<Session> {
        self.stream.set_nonblocking(true)?;
        let (reader, writer) = TcpStream::from_std(self.stream)?.into_split();
        let mut encoder = AsyncEncoder::<LocalMessage<LayerToProxyMessage>, _>::new(writer);
        let mut decoder = AsyncDecoder::<LocalMessage<ProxyToLayerMessage>, _>::new(reader);

        encoder
            .send(LocalMessage {
                message_id: 0,
                inner: LayerToProxyMessage::NewSession(NewSessionRequest {
                    parent_layer: None,
                    process_info,
                }),
            })
            .await?;

        match decoder.next().await {
            Some(Ok(LocalMessage {
                inner: ProxyToLayerMessage::NewSession(LayerId(id)),
                ..
            })) => tracing::info!(layer_id = id, "intproxy session started"),
            other => {
                bail!("unexpected response to the intproxy handshake: {other:?}");
            }
        }

        Ok(Session {
            encoder,
            decoder,
            request_rx: self.request_rx,
            pending: self.pending,
        })
    }
}

/// The start of the program's session in the intproxy, see [`ProxyConnection::spawn`].
pub struct SessionStart {
    /// ProxyConnection --the result of the session's start--> SessionStart
    started_rx: oneshot::Receiver<anyhow::Result<()>>,
}

impl SessionStart {
    /// Waits until the intproxy has started the session, for at most 10 seconds.
    pub async fn wait(self) -> anyhow::Result<()> {
        const SESSION_START_TIMEOUT: Duration = Duration::from_secs(10);

        match tokio::time::timeout(SESSION_START_TIMEOUT, self.started_rx).await {
            Ok(Ok(result)) => result,
            // The thread sends the result before it ends.
            Ok(Err(_)) => Err(anyhow!(
                "the intproxy connection ended before the session started",
            )),
            Err(_) => Err(anyhow!("the intproxy didn't start the session in time")),
        }
    }
}

/// The connection to the intproxy once the program's session has started.
struct Session {
    encoder: AsyncEncoder<LocalMessage<LayerToProxyMessage>, OwnedWriteHalf>,
    decoder: AsyncDecoder<LocalMessage<ProxyToLayerMessage>, OwnedReadHalf>,

    /// ProxyClient --requests--> Session
    request_rx: mpsc::UnboundedReceiver<Request>,

    pending: Arc<Pending>,
}

impl Session {
    /// Sends the requests and routes the responses until the connection fails, or until every
    /// [`ProxyClient`] is dropped.
    async fn run(self) -> anyhow::Result<()> {
        let Self {
            mut encoder,
            mut decoder,
            mut request_rx,
            pending,
        } = self;

        // Reading and writing run independently, because the intproxy writes its responses from
        // the same loop that reads the requests. If the session also stopped reading while it
        // writes, a large request and a large response, like a remote file's write and read,
        // would deadlock both sides.
        let pending = pending.as_ref();
        // reader --requests that release late responses--> writer
        let (release_tx, mut release_rx) = mpsc::unbounded_channel::<LayerToProxyMessage>();

        let write = async {
            loop {
                let (message_id, inner, responder) = tokio::select! {
                    biased;
                    Some(inner) = release_rx.recv() => (pending.next_id(), Some(inner), None),
                    request = request_rx.recv() => match request {
                        Some(Request {
                            message_id,
                            message,
                            responder,
                        }) => (message_id, message.take(), responder),
                        None => break,
                    },
                };
                let Some(inner) = inner else {
                    tracing::trace!(message_id, "not sending an abandoned intproxy request");
                    continue;
                };

                // The request is registered before it's sent, because the response may come right
                // away.
                if let Some(responder) = responder
                    && !pending.register(message_id, responder)
                {
                    tracing::trace!(?inner, "not sending an abandoned intproxy request");
                    continue;
                }

                tracing::trace!(message_id, ?inner, "sending an intproxy request");
                encoder.send(LocalMessage { message_id, inner }).await?;
            }

            anyhow::Ok(())
        };

        let read = async {
            loop {
                let Some(response) = decoder.next().await else {
                    bail!("the intproxy closed the connection");
                };
                let LocalMessage { message_id, inner } = response?;

                // `ProxyFailed` means that the intproxy can't serve the session anymore, for
                // example because it lost the agent, so the session ends as if the connection was
                // lost.
                if let ProxyToLayerMessage::ProxyFailed { message, .. } = &inner {
                    bail!("the intproxy failed: {message}");
                }
                tracing::trace!(message_id, ?inner, "received an intproxy response");

                let responder = pending.lock().remove(&message_id);
                let late = match responder {
                    Some(responder) => responder.send(inner).err(),
                    None => Some(inner),
                };

                if let Some(inner) = late {
                    let release = release_late(inner);
                    tracing::debug!(
                        message_id,
                        ?release,
                        "late intproxy response, which nobody waits for"
                    );
                    if let Some(release) = release {
                        let _ = release_tx.send(release);
                    }
                }
            }
        };

        // The connection ends when the write loop or the read loop ends.
        let result = tokio::select! {
            result = write => result,
            result = read => result,
        };

        // The clients share `pending`, so the responders in it would outlive the connection, and
        // their waiters would wait forever. Dropping the responders fails the waiters, as dropping
        // `request_rx` fails the requests that the connection hasn't sent yet.
        pending.lock().clear();

        result
    }
}
