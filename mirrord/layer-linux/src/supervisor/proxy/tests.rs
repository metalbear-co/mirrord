use core::assert_matches;
use std::net::TcpListener;

use mirrord_intproxy_protocol::{
    NetProtocol, OutgoingConnectRequest, OutgoingConnectResponse, OutgoingRequest,
    codec::{SyncDecoder, SyncEncoder},
};
use mirrord_protocol::{
    FileRequest,
    file::{FdOpenDirRequest, OpenFileRequest, WriteFileRequest, XstatRequest},
};
use rstest::rstest;

use super::*;

/// A remote error with an errno becomes that errno, and the errno of `NotFound` depends on what
/// the request operates on.
#[rstest]
#[case::remote_errno_of_a_path(
    FileTarget::Path,
    ResponseError::from(io::Error::from_raw_os_error(libc::EACCES)),
    libc::EACCES
)]
#[case::remote_errno_of_a_descriptor(
    FileTarget::Descriptor,
    ResponseError::from(io::Error::from_raw_os_error(libc::ENOSPC)),
    libc::ENOSPC
)]
#[case::path_not_a_directory(FileTarget::Path, ResponseError::NotDirectory(1), libc::ENOTDIR)]
#[case::descriptor_not_a_directory(
    FileTarget::Descriptor,
    ResponseError::NotDirectory(1),
    libc::ENOTDIR
)]
#[case::path_not_found(FileTarget::Path, ResponseError::NotFound(1), libc::ENOENT)]
#[case::descriptor_not_found(FileTarget::Descriptor, ResponseError::NotFound(3), libc::EBADF)]
fn file_errors(#[case] target: FileTarget, #[case] error: ResponseError, #[case] errno: i32) {
    assert_eq!(target.errno(&error), errno);
}

/// The intproxy's end of a client's connection, which a test drives.
struct Fake {
    decoder: SyncDecoder<LocalMessage<LayerToProxyMessage>, StdTcpStream>,
    encoder: SyncEncoder<LocalMessage<ProxyToLayerMessage>, StdTcpStream>,
}

impl Fake {
    /// Receives the client's next request.
    fn receive(&mut self) -> LocalMessage<LayerToProxyMessage> {
        self.decoder.receive().unwrap().unwrap()
    }

    /// Sends `inner` as the response to the request `message_id`.
    fn respond(&mut self, message_id: MessageId, inner: ProxyToLayerMessage) {
        self.encoder
            .send(&LocalMessage { message_id, inner })
            .unwrap();
        self.encoder.flush().unwrap();
    }
}

/// Returns a client connected to a fake intproxy after the handshake, the fake, and the receiver
/// of the result that the connection ends with.
fn connect() -> (
    ProxyClient,
    Fake,
    std::sync::mpsc::Receiver<anyhow::Result<()>>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let ours = StdTcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (theirs, _) = listener.accept().unwrap();

    let fake = thread::spawn(move || {
        let mut fake = Fake {
            decoder: SyncDecoder::new(theirs.try_clone().unwrap()),
            encoder: SyncEncoder::new(theirs),
        };
        let LocalMessage { message_id, .. } = fake.receive();
        fake.respond(message_id, ProxyToLayerMessage::NewSession(LayerId(1)));
        fake
    });

    let (client, connection) = ProxyClient::new(ours, DEFAULT_REMOTE_TIMEOUT);
    let process_info = ProcessInfo {
        pid: 1,
        parent_pid: 0,
        name: "test".to_owned(),
        cmdline: vec![],
        loaded: true,
    };
    let (exit_tx, exit_rx) = std::sync::mpsc::channel();
    connection
        .spawn(process_info, move |result| {
            let _ = exit_tx.send(result);
        })
        .unwrap();

    (client, fake.join().unwrap(), exit_rx)
}

fn soon() -> tokio::time::Instant {
    tokio::time::Instant::now() + Duration::from_millis(500)
}

fn open_request() -> OpenFileRequest {
    OpenFileRequest {
        path: "/remote/x".into(),
        open_options: Default::default(),
    }
}

/// A runtime whose workers poll the spawned requests while the test blocks on the fake.
fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

/// The client closes the remote files of late `Open` and `FdOpenDir` responses, and the requests
/// that the caller gave up on leave no pending entry.
#[test]
fn late_responses_are_released() {
    let runtime = runtime();
    let (client, mut fake, _) = connect();

    // The fake receives each request before its deadline, so that the connection sends it.
    let request = runtime.spawn({
        let client = client.clone();
        async move { client.request_with_deadline(open_request(), soon()).await }
    });
    let open = fake.receive();
    let error = runtime.block_on(request).unwrap().unwrap_err();
    assert_matches!(error, ProxyError::TimedOut);
    assert_eq!(client.pending.lock().len(), 0);
    fake.respond(
        open.message_id,
        ProxyToLayerMessage::File(FileResponse::Open(Ok(OpenFileResponse { fd: 7 }))),
    );
    let close = fake.receive();
    assert_matches!(
        close.inner,
        LayerToProxyMessage::File(FileRequest::Close(CloseFileRequest { fd: 7 }))
    );

    let request = runtime.spawn({
        let client = client.clone();
        async move {
            client
                .request_with_deadline(FdOpenDirRequest { remote_fd: 7 }, soon())
                .await
        }
    });
    let opendir = fake.receive();
    let error = runtime.block_on(request).unwrap().unwrap_err();
    assert_matches!(error, ProxyError::TimedOut);
    fake.respond(
        opendir.message_id,
        ProxyToLayerMessage::File(FileResponse::OpenDir(Ok(OpenDirResponse { fd: 9 }))),
    );
    let close = fake.receive();
    assert_matches!(
        close.inner,
        LayerToProxyMessage::File(FileRequest::CloseDir(CloseDirRequest { remote_fd: 9 }))
    );

    // A response in time reaches its caller, even with concurrent requests that the intproxy
    // answers in reverse order.
    let (first, second) = runtime.block_on(async {
        let first = tokio::spawn({
            let client = client.clone();
            async move {
                client
                    .request_with_deadline(
                        XstatRequest {
                            path: Some("/remote/a".into()),
                            fd: None,
                            follow_symlink: false,
                        },
                        soon(),
                    )
                    .await
            }
        });
        let second = tokio::spawn({
            let client = client.clone();
            async move {
                client
                    .request_with_deadline(
                        open_request(),
                        tokio::time::Instant::now() + Duration::from_secs(10),
                    )
                    .await
            }
        });
        let fake = tokio::task::spawn_blocking(move || {
            let a = fake.receive();
            let b = fake.receive();
            let (xstat, open) =
                if matches!(a.inner, LayerToProxyMessage::File(FileRequest::Open(..))) {
                    (b, a)
                } else {
                    (a, b)
                };
            fake.respond(
                open.message_id,
                ProxyToLayerMessage::File(FileResponse::Open(Ok(OpenFileResponse { fd: 3 }))),
            );
            (fake, xstat)
        });
        let second = second.await.unwrap();
        let first = first.await.unwrap();
        let (mut fake, xstat) = fake.await.unwrap();

        // The client drops the failed late response of the abandoned request, and releases
        // nothing.
        fake.respond(
            xstat.message_id,
            ProxyToLayerMessage::File(FileResponse::Open(Err(
                mirrord_protocol::ResponseError::NotImplemented,
            ))),
        );
        client.notify(CloseFileRequest { fd: 100 });
        let next = fake.receive();
        assert_matches!(
            next.inner,
            LayerToProxyMessage::File(FileRequest::Close(CloseFileRequest { fd: 100 })),
            "nothing must be released for a failed response"
        );
        (first, second)
    });
    assert_eq!(second.unwrap().unwrap().fd, 3);
    assert_matches!(first, Err(ProxyError::TimedOut));
    assert_eq!(client.pending.lock().len(), 0);
}

/// The client closes the outgoing connection of a late `Connect` success, because the program's
/// socket never connects to that outgoing connection.
#[test]
fn late_outgoing_connections_are_closed() {
    let runtime = runtime();
    let (client, mut fake, _) = connect();

    let request = runtime.spawn({
        let client = client.clone();
        async move {
            let request = OutgoingConnectRequest::new(
                "192.0.2.1:80".parse().unwrap(),
                NetProtocol::Stream,
                None,
            );
            client.request_with_deadline(request, soon()).await
        }
    });
    let connect = fake.receive();
    let error = runtime.block_on(request).unwrap().unwrap_err();
    assert_matches!(error, ProxyError::TimedOut);
    fake.respond(
        connect.message_id,
        ProxyToLayerMessage::Outgoing(OutgoingResponse::Connect(Ok(OutgoingConnectResponse {
            connection_id: 5,
            layer_address: "127.0.0.1:1234"
                .parse::<std::net::SocketAddr>()
                .unwrap()
                .into(),
            in_cluster_address: None,
        }))),
    );
    let close = fake.receive();
    assert_matches!(
        close.inner,
        LayerToProxyMessage::Outgoing(OutgoingRequest::Close(OutgoingConnCloseRequest {
            conn_id: 5
        }))
    );
    assert_eq!(client.pending.lock().len(), 0);
}

/// A request whose caller gave up before the connection sent it, for example because the
/// intproxy isn't reading, leaves no message in the queue. The message may be the data of a
/// large write, and the program may go on writing, so the queue would otherwise keep growing.
#[test]
fn abandoned_requests_drop_their_messages() {
    let runtime = runtime();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let ours = StdTcpStream::connect(listener.local_addr().unwrap()).unwrap();
    // The test never runs the connection, so the connection behaves like one that waits for the
    // intproxy to read.
    let (client, mut connection) = ProxyClient::new(ours, DEFAULT_REMOTE_TIMEOUT);

    let write = WriteFileRequest {
        fd: 3,
        write_bytes: vec![0; 1 << 20].into(),
    };
    let error = runtime
        .block_on(client.request_with_deadline(write, soon()))
        .unwrap_err();

    assert_matches!(error, ProxyError::TimedOut);
    let request = connection.request_rx.try_recv().unwrap();
    assert!(
        request.message.take().is_none(),
        "the queue kept the message of an abandoned request"
    );
}

/// A `ProxyFailed` from the intproxy ends the session with an error that holds the intproxy's
/// message, and fails the requests that wait for a response, rather than leaving them waiting
/// forever.
#[test]
fn proxy_failure_ends_the_session() {
    let runtime = runtime();
    let (client, mut fake, exit) = connect();

    let request = runtime.spawn({
        let client = client.clone();
        async move { client.request(open_request()).await }
    });
    let open = fake.receive();
    fake.respond(
        open.message_id,
        ProxyToLayerMessage::ProxyFailed {
            agent_reported: false,
            message: "the agent is gone".to_owned(),
        },
    );

    let error = exit.recv().unwrap().unwrap_err();
    assert!(error.to_string().contains("the agent is gone"), "{error}");
    let error = runtime.block_on(request).unwrap().unwrap_err();
    assert_matches!(error, ProxyError::ConnectionClosed);
}
