use core::assert_matches;
use std::{
    collections::HashMap,
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    str::FromStr,
    time::Duration,
};

use actix_codec::Framed;
use futures::{SinkExt, StreamExt};
use mirrord_config::{
    LayerFileConfig,
    config::{ConfigContext, MirrordConfig},
    experimental::ExperimentalFileConfig,
};
use mirrord_intproxy::{
    IntProxy, IntProxyIntervals, agent_conn::AgentConnection,
    session_monitor::chaos::ChaosWatcherRx,
};
use mirrord_protocol::{
    ClientMessage, ConnectionId, DaemonCodec, DaemonMessage, DnsLookupError, FileRequest,
    FileResponse, Payload, ResolveErrorKindInternal, ResponseError,
    dns::{AddressFamily, DnsLookup, GetAddrInfoRequestV2, GetAddrInfoResponse, LookupRecord},
    file::{
        AccessFileRequest, AccessFileResponse, CloseDirRequest, CloseFileRequest, DirEntryInternal,
        FdOpenDirRequest, GetDEnts64Request, GetDEnts64Response, MetadataInternal, OpenDirResponse,
        OpenFileRequest, OpenFileResponse, OpenOptionsInternal, ReadDirBatchRequest,
        ReadDirBatchResponse, ReadFileRequest, ReadLinkFileRequest, SeekFromInternal,
        XstatFsResponseV2, XstatRequest, XstatResponse,
    },
    outgoing::{
        DaemonConnect, DaemonConnectV2, LayerConnectV2, SocketAddress,
        seqpacket::{DaemonSeqpacket, LayerSeqpacket},
        tcp::{DaemonTcpOutgoing, LayerTcpOutgoing},
        udp::{DaemonUdpOutgoing, LayerUdpOutgoing},
    },
    tcp::{DaemonTcp, LayerTcp, NewTcpConnectionV1, TcpClose, TcpData},
    uid::Uid,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::watch,
};

use crate::Layer;

pub use files::Served;

mod dns;
mod files;
pub mod incoming;
pub mod outgoing;
mod process;

/// The file type of a directory in [`MetadataInternal::mode`], which holds an `st_mode` of Linux,
/// where the agent runs.
const S_IFDIR: u32 = 0o040000;

/// The file type of a regular file in [`MetadataInternal::mode`], see [`S_IFDIR`].
const S_IFREG: u32 = 0o100000;

/// The pod's address. The agent gives it as the local address of each outgoing connection that
/// [`TestIntProxy::answer_connect`] accepts, and the tests send the remote connections of the
/// incoming traffic to it, as the test programs of the incoming traffic expect by default (`POD_IP`
/// in `mirrord/layer-linux/apps/common/src/incoming.rs`).
pub const POD_IP: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 42));

/// The remote descriptor of `/etc/hostname` that [`TestIntProxy::try_recv`] serves to the seccomp
/// layer, which no test uses for its own files.
const HOSTNAME_FD: u64 = 0x4057;

/// What `/etc/hostname` holds for the seccomp layer, see [`TestIntProxy::try_recv`].
const HOSTNAME: &[u8] = b"metalbear-hostname\n";

/// A remote file, by the path or by the remote descriptor that a stat names it by.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum RemoteFile {
    Path(PathBuf),

    Fd(u64),
}

/// The name resolutions that [`TestIntProxy::try_recv`] answers, see
/// [`TestIntProxy::answer_names`].
struct Names {
    /// The addresses of each name that the remote resolves.
    addresses: HashMap<String, Vec<IpAddr>>,

    /// The names that the app resolved, each once, in the order of their first resolution.
    resolved: Vec<String>,
}

impl Names {
    /// Answers a request of a name resolution. Like the agent, it answers a name that has
    /// addresses, but none of the requested family, with the code `NOERROR`, and any other name
    /// without addresses with `NXDOMAIN`, which tells a resolver that the name doesn't exist at
    /// all.
    fn answer(&mut self, request: GetAddrInfoRequestV2) -> GetAddrInfoResponse {
        let ips = self.addresses.get(&request.node);
        let records: Vec<LookupRecord> = ips
            .into_iter()
            .flatten()
            .filter(|ip| match request.family {
                AddressFamily::Ipv4Only => ip.is_ipv4(),
                AddressFamily::Ipv6Only => ip.is_ipv6(),
                _ => true,
            })
            .map(|&ip| LookupRecord {
                name: request.node.clone(),
                ip,
            })
            .collect();
        let response = if records.is_empty() {
            let code = if ips.is_some() { 0 } else { 3 };
            Err(ResponseError::DnsLookup(DnsLookupError {
                kind: ResolveErrorKindInternal::NoRecordsFound(code),
            }))
        } else {
            Ok(DnsLookup(records))
        };

        if !self.resolved.contains(&request.node) {
            self.resolved.push(request.node);
        }

        GetAddrInfoResponse(response)
    }
}

pub struct TestIntProxy {
    codec: Framed<TcpStream, DaemonCodec>,
    num_connections: u64,

    /// The layer that the app runs under, which decides which sequences of requests the
    /// expectations accept.
    layer: Layer,

    /// The metadata of the remote files that the test has set up, or has seen the app create, such
    /// as a directory that the app made. [`Self::consume_xstats`] answers the stats of these files
    /// with it.
    files: HashMap<RemoteFile, MetadataInternal>,

    /// The name resolutions that [`Self::try_recv`] answers for the app, once a test calls
    /// [`Self::answer_names`].
    names: Option<Names>,
}

impl TestIntProxy {
    /// Starts the intproxy for an app under the `LD_PRELOAD` layer, see [`Self::for_layer`].
    pub async fn new(listener: TcpListener, config: Option<&Path>) -> Self {
        Self::for_layer(listener, config, Layer::Preload).await
    }

    /// Starts the intproxy for an app under `layer`, which decides which sequences of requests
    /// the expectations accept, see [`Self::try_recv`].
    pub async fn for_layer(listener: TcpListener, config: Option<&Path>, layer: Layer) -> Self {
        let fake_agent_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fake_agent_address = fake_agent_listener.local_addr().unwrap();
        let mut context = ConfigContext::default();
        let experimental_config = match config {
            Some(path) => {
                LayerFileConfig::from_path(path, &mut context)
                    .unwrap()
                    .generate_config(&mut context)
                    .unwrap()
                    .experimental
            }
            None => ExperimentalFileConfig::default()
                .generate_config(&mut context)
                .unwrap(),
        };

        let (_, chaos_rx) = watch::channel(Default::default());

        tokio::spawn(async move {
            let agent_conn = AgentConnection::new_for_raw_address(fake_agent_address)
                .await
                .unwrap();
            let intproxy = IntProxy::new_with_connection(
                agent_conn,
                listener,
                0,
                Default::default(),
                IntProxyIntervals {
                    ping: Duration::from_secs(60),
                    process_logging: Duration::from_secs(60),
                },
                &experimental_config,
                mirrord_intproxy::session_monitor::MonitorTx::disabled(),
                ChaosWatcherRx::new(chaos_rx),
            );
            intproxy
                .run(Duration::from_secs(15), Duration::from_secs(5))
                .await
                .unwrap();
            println!("test IntProxy finished");
        });

        let (stream, _buffer_size) = fake_agent_listener.accept().await.unwrap();
        let codec = Framed::new(stream, DaemonCodec::default());

        Self {
            codec,
            num_connections: 0,
            layer,
            files: HashMap::new(),
            names: None,
        }
    }

    pub async fn recv(&mut self) -> ClientMessage {
        self.try_recv().await.expect("intproxy connection closed")
    }

    pub async fn recv_tcp_connect(&mut self) -> (Uid, SocketAddr) {
        match self.recv().await {
            ClientMessage::TcpOutgoing(LayerTcpOutgoing::ConnectV2(LayerConnectV2 {
                uid,
                remote_address: SocketAddress::Ip(addr),
            })) => {
                println!("Received TCP connect request for address {addr} with uid {uid}");
                (uid, addr)
            }
            other => panic!("unexpected message received from the intproxy: {other:?}"),
        }
    }

    pub async fn send_tcp_connect_ok(
        &mut self,
        uid: Uid,
        connection_id: ConnectionId,
        remote_addr: SocketAddr,
        local_addr: SocketAddr,
    ) {
        self.send(DaemonMessage::TcpOutgoing(DaemonTcpOutgoing::ConnectV2(
            DaemonConnectV2 {
                uid,
                connect: Ok(DaemonConnect {
                    connection_id,
                    remote_address: remote_addr.into(),
                    local_address: local_addr.into(),
                }),
            },
        )))
        .await
    }

    pub async fn recv_udp_connect(&mut self) -> (Uid, SocketAddr) {
        match self.recv().await {
            ClientMessage::UdpOutgoing(LayerUdpOutgoing::ConnectV2(LayerConnectV2 {
                uid,
                remote_address: SocketAddress::Ip(addr),
            })) => {
                println!("Received UDP connect request for address {addr} with uid {uid}");
                (uid, addr)
            }
            other => panic!("unexpected message received from the intproxy: {other:?}"),
        }
    }

    pub async fn send_udp_connect_ok(
        &mut self,
        uid: Uid,
        connection_id: ConnectionId,
        remote_addr: SocketAddr,
        local_addr: SocketAddr,
    ) {
        self.send(DaemonMessage::UdpOutgoing(DaemonUdpOutgoing::ConnectV2(
            DaemonConnectV2 {
                uid,
                connect: Ok(DaemonConnect {
                    connection_id,
                    remote_address: remote_addr.into(),
                    local_address: local_addr.into(),
                }),
            },
        )))
        .await
    }

    pub async fn recv_seqpacket_connect(&mut self) -> (Uid, SocketAddress) {
        match self.recv().await {
            ClientMessage::SeqpacketOutgoing(LayerSeqpacket::ConnectV2(LayerConnectV2 {
                uid,
                remote_address,
            })) => {
                println!(
                    "Received seqpacket connect request for address {remote_address} with uid {uid}"
                );
                (uid, remote_address)
            }
            other => panic!("unexpected message received from the intproxy: {other:?}"),
        }
    }

    pub async fn send_seqpacket_connect_ok(
        &mut self,
        uid: Uid,
        connection_id: ConnectionId,
        remote_address: SocketAddress,
        local_address: SocketAddress,
    ) {
        self.send(DaemonMessage::SeqpacketOutgoing(
            DaemonSeqpacket::ConnectV2(DaemonConnectV2 {
                uid,
                connect: Ok(DaemonConnect {
                    connection_id,
                    remote_address,
                    local_address,
                }),
            }),
        ))
        .await
    }

    /// Receives the next message for the agent, or [`None`] once the intproxy is gone.
    ///
    /// Under the seccomp layer, this answers the reads of the remote `/etc/hostname` by itself.
    /// The seccomp layer reads the file at the app's first `uname`, which runtimes like Node call
    /// while they start, so a test can't tell when the read comes. The `LD_PRELOAD` layer reads
    /// the file only when the app calls `gethostname`, which the tests expect where it happens.
    ///
    /// Once a test calls [`Self::answer_names`], this answers the app's name resolutions too, and,
    /// under the seccomp layer, the stats and opens of the remote `/etc/hosts` that come before
    /// them.
    pub async fn try_recv(&mut self) -> Option<ClientMessage> {
        loop {
            let message = self.recv_any().await?;
            let answers_hostname = self.layer != Layer::Preload;
            let error = |errno| ResponseError::from(io::Error::from_raw_os_error(errno));

            match message {
                ClientMessage::FileRequest(FileRequest::Open(OpenFileRequest {
                    path,
                    open_options,
                })) if answers_hostname
                    && path == Path::new("/etc/hostname")
                    && open_options
                        == (OpenOptionsInternal {
                            read: true,
                            ..Default::default()
                        }) =>
                {
                    self.send(DaemonMessage::File(FileResponse::Open(Ok(
                        OpenFileResponse { fd: HOSTNAME_FD },
                    ))))
                    .await;
                }
                ClientMessage::FileRequest(FileRequest::Read(ReadFileRequest {
                    remote_fd: HOSTNAME_FD,
                    ..
                })) if answers_hostname => self.answer_file_read(HOSTNAME.to_vec()).await,
                ClientMessage::FileRequest(FileRequest::Close(CloseFileRequest {
                    fd: HOSTNAME_FD,
                })) if answers_hostname => {}

                ClientMessage::GetAddrInfoRequestV2(request)
                    if let Some(names) = &mut self.names =>
                {
                    let response = names.answer(request);
                    self.send(DaemonMessage::GetAddrInfoResponse(response))
                        .await;
                }
                ClientMessage::FileRequest(FileRequest::Xstat(XstatRequest {
                    path: Some(path),
                    ..
                })) if self.layer != Layer::Preload
                    && self.names.is_some()
                    && path == Path::new("/etc/hosts") =>
                {
                    self.send(DaemonMessage::File(FileResponse::Xstat(Err(error(
                        libc::ENOENT,
                    )))))
                    .await;
                }
                ClientMessage::FileRequest(FileRequest::Open(OpenFileRequest { path, .. }))
                    if self.layer != Layer::Preload
                        && self.names.is_some()
                        && path == Path::new("/etc/hosts") =>
                {
                    self.send(DaemonMessage::File(FileResponse::Open(Err(error(
                        libc::ENOENT,
                    )))))
                    .await;
                }

                other => break Some(other),
            }
        }
    }

    /// Makes [`Self::try_recv`] answer the app's name resolutions from now on: a name in `names`
    /// with its addresses, and any other name with no addresses. The names that the app resolves
    /// are in [`Self::resolved_names`].
    ///
    /// The `LD_PRELOAD` layer sends one request for each resolution of the app. Under the seccomp
    /// layer, the app's resolver reads the remote `/etc/hosts` first, which this answers as
    /// missing, and then queries the DNS server of the supervisor, which sends one request for
    /// each query, like one for the IPv4 and one for the IPv6 addresses of the name.
    pub fn answer_names<'a>(&mut self, names: impl IntoIterator<Item = (&'a str, IpAddr)>) {
        let mut addresses: HashMap<String, Vec<IpAddr>> = HashMap::new();
        for (name, ip) in names {
            addresses.entry(name.to_owned()).or_default().push(ip);
        }

        self.names = Some(Names {
            addresses,
            resolved: Vec::new(),
        });
    }

    /// The names that the app resolved since [`Self::answer_names`], each once, in the order of
    /// their first resolution.
    pub fn resolved_names(&self) -> &[String] {
        self.names
            .as_ref()
            .map(|names| names.resolved.as_slice())
            .unwrap_or_default()
    }

    /// Receives the next message for the agent, or [`None`] once the intproxy is gone. Answers the
    /// intproxy's own messages that come before it, such as pings.
    async fn recv_any(&mut self) -> Option<ClientMessage> {
        loop {
            let msg = self.codec.next().await?.expect("inproxy connection failed");

            match msg {
                ClientMessage::Ping => {
                    self.send(DaemonMessage::Pong).await;
                }
                ClientMessage::SwitchProtocolVersion(version) => {
                    self.send(DaemonMessage::SwitchProtocolVersionResponse(version))
                        .await;
                }
                ClientMessage::ReadyForLogs => {}
                other => break Some(other),
            }
        }
    }

    pub async fn send(&mut self, msg: DaemonMessage) {
        self.codec
            .send(msg)
            .await
            .expect("intproxy connection failed");
    }

    pub async fn new_with_app_port(
        listener: TcpListener,
        app_port: u16,
        config: Option<&Path>,
        layer: Layer,
    ) -> Self {
        let mut res = Self::for_layer(listener, config, layer).await;

        let msg = res.recv().await;
        println!("Got first message from library: {:?}", msg);

        match msg {
            ClientMessage::Tcp(LayerTcp::PortSubscribe(port)) => {
                assert_eq!(app_port, port);
                res.send(DaemonMessage::Tcp(DaemonTcp::SubscribeResult(Ok(port))))
                    .await;
                res
            }
            ClientMessage::FileRequest(FileRequest::Open(OpenFileRequest {
                path,
                open_options:
                    OpenOptionsInternal {
                        read: true,
                        write: false,
                        append: false,
                        truncate: false,
                        create: false,
                        create_new: false,
                    },
            })) => {
                assert_eq!(path, PathBuf::from("/etc/hostname"));

                res.handle_gethostname::<false>(Some(app_port)).await;
                res
            }
            unexpected => panic!("Initialized connection with unexpected message {unexpected:#?}"),
        }
    }

    /// Handles the `gethostname` hook that fiddles with the agent's file system by opening
    /// `/etc/hostname` remotely.
    ///
    /// This hook leverages our ability of opening a file on the agent's `FileManager` to `open`,
    /// `read`, and `close` the `/etc/hostname` file, and thus some of the integration tests that
    /// rely on hostname resolving must handle these messages before we resume the normal flow for
    /// mirroring/stealing/outgoing traffic.
    ///
    /// ## Args
    ///
    /// - `FIRST_CALL`: some tests will consume the first message from [`Self::codec`], so we use
    ///   this `const` to check if we should call `codec.next` or if it was already called for us.
    ///   If you're using `LayerConnection::get_initialized_connection_with_port`, you should set
    ///   this to `false`.
    pub async fn handle_gethostname<const FIRST_CALL: bool>(
        &mut self,
        app_port: Option<u16>,
    ) -> Option<()> {
        // Should we call `codec.next` or was it called outside already?
        if FIRST_CALL {
            // open file
            let open_file_request = self.recv().await;

            assert_eq!(
                open_file_request,
                ClientMessage::FileRequest(FileRequest::Open(OpenFileRequest {
                    path: PathBuf::from("/etc/hostname"),
                    open_options: OpenOptionsInternal {
                        read: true,
                        write: false,
                        append: false,
                        truncate: false,
                        create: false,
                        create_new: false
                    }
                }))
            );
        }
        self.answer_file_open().await;

        // read file
        let read_request = self
            .codec
            .next()
            .await
            .expect("Read request success!")
            .expect("Read request exists!");
        assert_eq!(
            read_request,
            ClientMessage::FileRequest(FileRequest::Read(ReadFileRequest {
                remote_fd: 0xb16,
                buffer_size: 256,
            }))
        );

        self.answer_file_read(b"metalbear-hostname".to_vec()).await;

        // TODO(alex): Add a wait time here, we can end up in the "Close request success" error.
        // close file (very rarely?).
        let close_request = self
            .codec
            .next()
            .await
            .expect("Close request success!")
            .expect("Close request exists!");

        println!("Should be a close file request: {close_request:#?}");
        assert_eq!(
            close_request,
            ClientMessage::FileRequest(FileRequest::Close(
                mirrord_protocol::file::CloseFileRequest { fd: 0xb16 }
            ))
        );

        let port = app_port?;
        let port_subscribe = self
            .codec
            .next()
            .await
            .expect("PortSubscribe request success!")
            .expect("PortSubscribe request exists!");
        assert_eq!(
            port_subscribe,
            ClientMessage::Tcp(LayerTcp::PortSubscribe(port))
        );

        self.codec
            .send(DaemonMessage::Tcp(DaemonTcp::SubscribeResult(Ok(port))))
            .await
            .expect("failed to send PortSubscribe result");

        Some(())
    }

    /// Send the layer a message telling it the target got a new incoming connection.
    /// There is no such actual connection, because there is no target, but the layer should start
    /// a mirror connection with the application.
    /// Return the id of the new connection.
    pub async fn send_new_connection(&mut self, port: u16) -> u64 {
        let new_connection_id = self.num_connections;
        self.codec
            .send(DaemonMessage::Tcp(DaemonTcp::NewConnectionV1(
                NewTcpConnectionV1 {
                    connection_id: new_connection_id,
                    remote_address: "127.0.0.1".parse().unwrap(),
                    destination_port: port,
                    source_port: "31415".parse().unwrap(),
                    local_address: "1.1.1.1".parse().unwrap(),
                },
            )))
            .await
            .unwrap();
        self.num_connections += 1;
        new_connection_id
    }

    async fn send_tcp_data(&mut self, message_data: &str, connection_id: u64) {
        self.codec
            .send(DaemonMessage::Tcp(DaemonTcp::Data(TcpData {
                connection_id,
                bytes: Payload::copy_from(message_data),
            })))
            .await
            .unwrap();
    }

    /// Send the layer a message telling it the target got a new incoming connection.
    /// There is no such actual connection, because there is no target, but the layer should start
    /// a mirror connection with the application.
    /// Return the id of the new connection.
    pub async fn send_close(&mut self, connection_id: u64) {
        self.codec
            .send(DaemonMessage::Tcp(DaemonTcp::Close(TcpClose {
                connection_id,
            })))
            .await
            .unwrap();
    }

    /// Tell the layer there is a new incoming connection, then send data "from that connection".
    pub async fn send_connection_then_data(&mut self, message_data: &str, port: u16) {
        let new_connection_id = self.send_new_connection(port).await;
        self.send_tcp_data(message_data, new_connection_id).await;
        self.send_close(new_connection_id).await;
    }

    /// Verify layer hooks an `open` of file `file_name` with only read flag set. Send back answer
    /// with given `fd`.
    pub async fn expect_file_open_for_reading(&mut self, file_name: &str, fd: u64) {
        self.expect_file_open_with_options(
            file_name,
            fd,
            OpenOptionsInternal {
                read: true,
                write: false,
                append: false,
                truncate: false,
                create: false,
                create_new: false,
            },
        )
        .await
    }

    /// Verify layer hooks an `open` of file `file_name` with read flag set, and any other flags.
    /// Send back answer with given `fd`.
    pub async fn expect_file_open_with_read_flag(&mut self, file_name: &str, fd: u64) {
        // Verify the app tries to open the expected file.
        assert_matches!(
            self.recv_after_seccomp_stats().await,
            ClientMessage::FileRequest(FileRequest::Open(
                mirrord_protocol::file::OpenFileRequest {
                    path,
                    open_options: OpenOptionsInternal { read: true, .. },
                }
            )) if path.to_str().unwrap() == file_name
        );

        // Answer open.
        self.codec
            .send(DaemonMessage::File(mirrord_protocol::FileResponse::Open(
                Ok(mirrord_protocol::file::OpenFileResponse { fd }),
            )))
            .await
            .unwrap();
    }

    /// Verify layer hooks an `open` of file `file_name` with write, truncate and create flags set.
    /// Send back answer with given `fd`.
    pub async fn expect_file_open_for_writing(&mut self, file_name: &str, fd: u64) {
        self.expect_file_open_with_options(
            file_name,
            fd,
            OpenOptionsInternal {
                read: true,
                write: true,
                append: false,
                truncate: true,
                create: true,
                create_new: false,
            },
        )
        .await
    }

    /// Verify layer hooks an `open` of file `file_name` with given open options, send back answer
    /// with given `fd`.
    ///
    /// When `open_options` may create the file, the seccomp layer first tries to create it with
    /// `create_new`, to learn whether the open creates the file and so must give it the app's
    /// mode. This answers that the file exists, so the seccomp layer then opens the existing file
    /// with `open_options`.
    pub async fn expect_file_open_with_options(
        &mut self,
        file_name: &str,
        fd: u64,
        open_options: OpenOptionsInternal,
    ) {
        let open = |open_options| {
            ClientMessage::FileRequest(FileRequest::Open(OpenFileRequest {
                path: file_name.into(),
                open_options,
            }))
        };
        let exclusive = OpenOptionsInternal {
            write: true,
            truncate: false,
            create: false,
            create_new: true,
            ..open_options
        };

        // Consume xstat calls, if any.
        let mut message = self.consume_xstats().await;
        if self.layer != Layer::Preload
            && open_options.create
            && !open_options.create_new
            && message == open(exclusive)
        {
            self.send(DaemonMessage::File(FileResponse::Open(Err(
                ResponseError::from(io::Error::from_raw_os_error(libc::EEXIST)),
            ))))
            .await;
            message = self.consume_xstats().await;
        }

        // Verify the app tries to open the expected file.
        assert_eq!(message, open(open_options));

        // Answer open.
        self.codec
            .send(DaemonMessage::File(mirrord_protocol::FileResponse::Open(
                Ok(mirrord_protocol::file::OpenFileResponse { fd }),
            )))
            .await
            .unwrap();
    }

    /// Expects the layer's read-only open of the directory `dir_name`, and answers it with the
    /// remote descriptor `fd`.
    ///
    /// The seccomp layer stats the path before it opens it, to learn the file type, so this
    /// answers that the path is a directory.
    pub async fn expect_dir_open(&mut self, dir_name: &str, fd: u64) {
        let directory = MetadataInternal {
            mode: S_IFDIR | 0o755,
            ..Default::default()
        };
        self.files
            .insert(RemoteFile::Path(dir_name.into()), directory);
        self.files.insert(RemoteFile::Fd(fd), directory);

        self.expect_file_open_for_reading(dir_name, fd).await
    }

    /// Serves the app's listing of the remote directory `dir_name`, which holds `entries`, under
    /// the remote descriptor `fd`, until the app closes the directory.
    ///
    /// The `LD_PRELOAD` layer reads the entries of a Go program's `getdents64` with
    /// [`FileRequest::GetDEnts64`], until a read returns none. Otherwise, the layer opens a stream
    /// of the directory with [`FileRequest::FdOpenDir`], and the intproxy reads the stream's entries
    /// with [`FileRequest::ReadDirBatch`].
    ///
    /// The seccomp layer may close the stream and the directory only once the app has exited. So
    /// after the entries, this serves the listing until the intproxy is gone, see
    /// [`Self::answer_dir_end`].
    pub async fn expect_dir_listing(
        &mut self,
        dir_name: &str,
        fd: u64,
        entries: Vec<DirEntryInternal>,
    ) {
        /// The remote descriptor of the directory stream that this gives the seccomp layer.
        const DIR_STREAM_FD: u64 = 0xd1e;

        self.expect_dir_open(dir_name, fd).await;

        match self.consume_xstats().await {
            ClientMessage::FileRequest(FileRequest::GetDEnts64(GetDEnts64Request {
                remote_fd,
                ..
            })) if remote_fd == fd => {
                let result_size: u64 = entries
                    .iter()
                    .map(|entry| u64::from(entry.get_d_reclen64()))
                    .sum();
                self.send(DaemonMessage::File(FileResponse::GetDEnts64(Ok(
                    GetDEnts64Response {
                        fd,
                        entries,
                        result_size,
                    },
                ))))
                .await;

                // The caller reads until a read returns no entries.
                assert_matches!(
                    self.recv().await,
                    ClientMessage::FileRequest(FileRequest::GetDEnts64(GetDEnts64Request {
                        remote_fd,
                        ..
                    })) if remote_fd == fd
                );
                self.send(DaemonMessage::File(FileResponse::GetDEnts64(Ok(
                    GetDEnts64Response {
                        fd,
                        entries: Vec::new(),
                        result_size: 0,
                    },
                ))))
                .await;
                self.expect_file_close(fd).await;
            }
            ClientMessage::FileRequest(FileRequest::FdOpenDir(FdOpenDirRequest { remote_fd }))
                if remote_fd == fd =>
            {
                self.send(DaemonMessage::File(FileResponse::OpenDir(Ok(
                    OpenDirResponse { fd: DIR_STREAM_FD },
                ))))
                .await;

                assert_matches!(
                    self.consume_xstats().await,
                    ClientMessage::FileRequest(FileRequest::ReadDirBatch(ReadDirBatchRequest {
                        remote_fd: DIR_STREAM_FD,
                        ..
                    }))
                );
                self.send(DaemonMessage::File(FileResponse::ReadDirBatch(Ok(
                    ReadDirBatchResponse {
                        fd: DIR_STREAM_FD,
                        dir_entries: entries,
                    },
                ))))
                .await;
                self.answer_dir_end(fd, DIR_STREAM_FD).await;
            }
            other => panic!("expected a listing of {dir_name}, got {other:?}"),
        }
    }

    /// Answers the app's further reads of the stream `stream_fd` of the remote directory `fd` with
    /// no entries, until the intproxy is gone. Accepts the closes of the stream and of the
    /// directory, which the seccomp layer sends once the app has exited, if the app doesn't close
    /// them itself.
    pub async fn answer_dir_end(&mut self, fd: u64, stream_fd: u64) {
        while let Some(message) = self.try_consume_xstats().await {
            match message {
                ClientMessage::FileRequest(FileRequest::ReadDirBatch(ReadDirBatchRequest {
                    remote_fd,
                    ..
                })) if remote_fd == stream_fd => {
                    self.send(DaemonMessage::File(FileResponse::ReadDirBatch(Ok(
                        ReadDirBatchResponse {
                            fd: stream_fd,
                            dir_entries: Vec::new(),
                        },
                    ))))
                    .await;
                }
                ClientMessage::FileRequest(FileRequest::CloseDir(CloseDirRequest {
                    remote_fd,
                })) if remote_fd == stream_fd => {}
                ClientMessage::FileRequest(FileRequest::Close(CloseFileRequest { fd: closed }))
                    if closed == fd => {}
                other => panic!("expected the end of a directory listing, got {other:?}"),
            }
        }
    }

    /// Handles an app trying to call `libc::rename` on a path.
    ///
    /// Both `old_path` and `new_path` go through the agent.
    pub async fn expect_file_rename(&mut self, old_path: &str, new_path: &str) {
        // Verify the app tries to rename the expected file.
        assert_eq!(
            self.recv().await,
            ClientMessage::FileRequest(FileRequest::Rename(
                mirrord_protocol::file::RenameRequest {
                    old_path: old_path.to_owned().into(),
                    new_path: new_path.to_owned().into(),
                }
            ))
        );

        // Answer rename.
        self.codec
            .send(DaemonMessage::File(mirrord_protocol::FileResponse::Rename(
                Ok(()),
            )))
            .await
            .unwrap();
    }

    /// Like the other expect_file_open_... but where we don't compare to predefined open options.
    pub async fn expect_file_open_with_whatever_options(&mut self, file_name: &str, fd: u64) {
        // Verify the app tries to open the expected file.
        assert_matches!(
            self.recv_after_seccomp_stats().await,
            ClientMessage::FileRequest(FileRequest::Open(
                mirrord_protocol::file::OpenFileRequest {
                    path,
                    open_options: _,
                }
            )) if path.to_str().unwrap() == file_name
        );

        // Answer open.
        self.codec
            .send(DaemonMessage::File(mirrord_protocol::FileResponse::Open(
                Ok(mirrord_protocol::file::OpenFileResponse { fd }),
            )))
            .await
            .unwrap();
    }

    /// Makes a [`FileRequest::ReadLink`], and answers it.
    pub async fn expect_read_link(&mut self, file_name: &str) {
        // Expecting `readlink` call with path.
        assert_matches!(
            self.recv().await,
            ClientMessage::FileRequest(FileRequest::ReadLink(
                mirrord_protocol::file::ReadLinkFileRequest { path }
            )) if path.to_str().unwrap() == file_name
        );

        // Answer `readlink`.
        self.codec
            .send(DaemonMessage::File(
                mirrord_protocol::FileResponse::ReadLink(Ok(
                    mirrord_protocol::file::ReadLinkFileResponse {
                        path: PathBuf::from_str("/gatos/rajado.txt")
                            .expect("Valid path `rajado.txt`!"),
                    },
                )),
            ))
            .await
            .unwrap();
    }

    /// Makes a [`FileRequest::MakeDir`] and answers it.
    ///
    /// The `LD_PRELOAD` layer sends the app's mode as it is, for the agent's umask to apply, so the
    /// mode must be `expected_mode`. The seccomp layer applies the app's umask to the mode, as the
    /// kernel does, so the mode may lack bits of `expected_mode`. The seccomp layer then checks the
    /// mode of the directory with a stat, which [`Self::consume_xstats`] answers with the mode of
    /// the request.
    pub async fn expect_make_dir(&mut self, expected_dir_name: &str, expected_mode: u32) {
        // Expecting `mkdir` call with path.
        let message = self.recv().await;
        let ClientMessage::FileRequest(FileRequest::MakeDir(
            mirrord_protocol::file::MakeDirRequest { pathname, mode },
        )) = message
        else {
            panic!("expected a `MakeDir` of {expected_dir_name}, got {message:?}");
        };
        assert_eq!(pathname, Path::new(expected_dir_name));
        if self.layer == Layer::Preload {
            assert_eq!(mode, expected_mode);
        } else {
            assert_eq!(
                mode & !expected_mode,
                0,
                "the mode {mode:o} has bits that {expected_mode:o} lacks"
            );
        }
        self.files.insert(
            RemoteFile::Path(pathname),
            MetadataInternal {
                mode: S_IFDIR | mode,
                ..Default::default()
            },
        );

        // Answer `mkdir`.
        self.codec
            .send(DaemonMessage::File(
                mirrord_protocol::FileResponse::MakeDir(Ok(())),
            ))
            .await
            .unwrap();
    }

    /// Makes a [`FileRequest::StatFsV2`] and answers it.
    pub async fn expect_statfs(&mut self, expected_path: &str) {
        // Expecting `statfs` call with path.
        assert_matches!(
            self.recv().await,
            ClientMessage::FileRequest(FileRequest::StatFsV2(
                mirrord_protocol::file::StatFsRequestV2 { path }
            )) if path.to_str().unwrap() == expected_path
        );

        // Answer `statfs`.
        self.codec
            .send(DaemonMessage::File(FileResponse::XstatFsV2(Ok(
                XstatFsResponseV2 {
                    metadata: Default::default(),
                },
            ))))
            .await
            .unwrap();
    }

    /// Makes a [`FileRequest::XstatFsV2`] and answers it.
    pub async fn expect_fstatfs(&mut self, expected_fd: u64) {
        // Expecting `fstatfs` call with path.
        assert_matches!(
            self.recv().await,
            ClientMessage::FileRequest(FileRequest::XstatFsV2(
                mirrord_protocol::file::XstatFsRequestV2 { fd }
            )) if expected_fd == fd
        );

        // Answer `fstatfs`.
        self.codec
            .send(DaemonMessage::File(FileResponse::XstatFsV2(Ok(
                XstatFsResponseV2 {
                    metadata: Default::default(),
                },
            ))))
            .await
            .unwrap();
    }

    /// Makes a [`FileRequest::RemoveDir`] and answers it.
    pub async fn expect_remove_dir(&mut self, expected_dir_name: &str) {
        // Expecting `rmdir` call with path.
        assert_matches!(
            self.recv_after_seccomp_stats().await,
            ClientMessage::FileRequest(FileRequest::RemoveDir(
                mirrord_protocol::file::RemoveDirRequest { pathname }
            )) if pathname.to_str().unwrap() == expected_dir_name
        );
        self.files
            .remove(&RemoteFile::Path(expected_dir_name.into()));

        // Answer `rmdir`.
        self.codec
            .send(DaemonMessage::File(
                mirrord_protocol::FileResponse::RemoveDir(Ok(())),
            ))
            .await
            .unwrap();
    }

    /// Verify that the passed message (not the next message from self.codec!) is a file read.
    /// Return buffer size.
    pub async fn expect_message_file_read(message: ClientMessage, expected_fd: u64) -> u64 {
        // Verify the app reads the file.
        if let ClientMessage::FileRequest(FileRequest::Read(
            mirrord_protocol::file::ReadFileRequest {
                remote_fd: requested_fd,
                buffer_size,
            },
        )) = message
        {
            assert_eq!(expected_fd, requested_fd);
            return buffer_size;
        }
        panic!("Expected Read FileRequest. Got {message:?}");
    }

    /// Verify the layer hooks a read of `expected_fd`, return buffer size.
    pub async fn expect_only_file_read(&mut self, expected_fd: u64) -> u64 {
        // Verify the app reads the file.
        Self::expect_message_file_read(self.recv().await, expected_fd).await
    }

    pub async fn answer_file_open(&mut self) {
        self.codec
            .send(DaemonMessage::File(FileResponse::Open(Ok(
                mirrord_protocol::file::OpenFileResponse { fd: 0xb16 },
            ))))
            .await
            .unwrap();
    }

    /// Send file read response with given `contents`.
    pub async fn answer_file_read(&mut self, contents: Vec<u8>) {
        let read_amount = contents.len();
        self.codec
            .send(DaemonMessage::File(FileResponse::Read(Ok(
                mirrord_protocol::file::ReadFileResponse {
                    bytes: contents.into(),
                    read_amount: read_amount as u64,
                },
            ))))
            .await
            .unwrap();
    }

    /// Answer an already verified file read request, then expect another one and answer with 0
    /// bytes.
    pub async fn answer_file_read_twice(
        &mut self,
        contents: &str,
        expected_fd: u64,
        buffer_size: u64,
    ) {
        let contents = contents
            .as_bytes()
            .get(0..buffer_size as usize)
            .unwrap_or(contents.as_bytes())
            .to_vec();
        self.answer_file_read(contents).await;
        // last call returns 0.
        let _buffer_size = self.expect_only_file_read(expected_fd).await;
        self.answer_file_read(vec![]).await;
    }

    /// Verify the layer hooks a read of `expected_fd`, return buffer size.
    pub async fn expect_file_read(&mut self, contents: &str, expected_fd: u64) {
        let buffer_size = self.expect_only_file_read(expected_fd).await;
        self.answer_file_read_twice(contents, expected_fd, buffer_size)
            .await
    }

    /// Verify the layer hooks a read of `expected_fd`, return buffer size.
    pub async fn consume_xstats_then_expect_file_read(&mut self, contents: &str, expected_fd: u64) {
        let message = self.consume_xstats().await;
        let buffer_size = Self::expect_message_file_read(message, expected_fd).await;
        self.answer_file_read_twice(contents, expected_fd, buffer_size)
            .await
    }

    /// For when the application does not keep reading until it gets 0 bytes.
    pub async fn expect_single_file_read(&mut self, contents: &str, expected_fd: u64) {
        let buffer_size = self.expect_only_file_read(expected_fd).await;
        let contents = contents
            .as_bytes()
            .get(0..buffer_size as usize)
            .unwrap_or(contents.as_bytes())
            .to_vec();
        self.answer_file_read(contents).await;
    }

    /// Verify that the layer sends a file write request with the expected contents.
    /// Send back response.
    pub async fn consume_xstats_then_expect_file_write(&mut self, contents: &str, fd: u64) {
        let message = self.consume_xstats().await;
        assert_eq!(
            message,
            ClientMessage::FileRequest(FileRequest::Write(
                mirrord_protocol::file::WriteFileRequest {
                    fd,
                    write_bytes: Payload::copy_from(contents),
                }
            ))
        );

        let written_amount = contents.len() as u64;
        self.codec
            .send(DaemonMessage::File(FileResponse::Write(Ok(
                mirrord_protocol::file::WriteFileResponse { written_amount },
            ))))
            .await
            .unwrap();
    }

    /// Verify that the layer sends a file write request with the expected contents.
    /// Send back response.
    pub async fn consume_xstats_then_expect_file_lseek(
        &mut self,
        seek_from: SeekFromInternal,
        fd: u64,
    ) {
        let message = self.consume_xstats().await;
        assert_eq!(
            message,
            ClientMessage::FileRequest(FileRequest::Seek(
                mirrord_protocol::file::SeekFileRequest { fd, seek_from }
            ))
        );

        self.codec
            .send(DaemonMessage::File(FileResponse::Seek(Ok(
                mirrord_protocol::file::SeekFileResponse { result_offset: 0 },
            ))))
            .await
            .unwrap();
    }

    /// Read next layer message and verify it's a close request.
    pub async fn expect_file_close(&mut self, fd: u64) {
        assert_eq!(
            self.recv().await,
            ClientMessage::FileRequest(FileRequest::Close(
                mirrord_protocol::file::CloseFileRequest { fd }
            ))
        );
        self.files.remove(&RemoteFile::Fd(fd));
    }

    /// Verify the next message from the layer is an access to the given path with the given mode.
    /// Send back a response.
    pub async fn expect_file_access(&mut self, pathname: PathBuf, mode: u8) {
        assert_eq!(
            self.recv().await,
            ClientMessage::FileRequest(FileRequest::Access(AccessFileRequest { pathname, mode }))
        );

        self.codec
            .send(DaemonMessage::File(FileResponse::Access(Ok(
                AccessFileResponse {},
            ))))
            .await
            .unwrap();
    }

    /// Assert that the layer sends an xstat request with the given fd, answer the request with the
    /// given metadata. Later stats of the file get the same metadata, see
    /// [`Self::consume_xstats`].
    pub async fn expect_xstat_with_metadata(
        &mut self,
        path: Option<PathBuf>,
        fd: Option<u64>,
        metadata: MetadataInternal,
    ) {
        assert_eq!(
            self.recv().await,
            ClientMessage::FileRequest(FileRequest::Xstat(XstatRequest {
                path: path.clone(),
                fd,
                follow_symlink: true,
            }))
        );
        if let Some(file) = path.map(RemoteFile::Path).or(fd.map(RemoteFile::Fd)) {
            self.files.insert(file, metadata);
        }

        self.codec
            .send(DaemonMessage::File(FileResponse::Xstat(Ok(
                XstatResponse { metadata },
            ))))
            .await
            .unwrap();
    }

    /// Assert that the layer sends an xstat request with the given fd, answer the request.
    pub async fn expect_xstat(&mut self, path: Option<PathBuf>, fd: Option<u64>) {
        self.expect_xstat_with_metadata(path, fd, Default::default())
            .await
    }

    /// Answers the layer's lookup of the remote `path` for the app's `realpath`, whose result is
    /// `resolved`. The result exists with default metadata when `exists`, and is missing
    /// otherwise.
    ///
    /// The `LD_PRELOAD` layer makes the path absolute by itself, and asks the agent about the
    /// result with an [`XstatRequest`]. Under the seccomp layer, libc's `realpath` reads each
    /// component of the path as a symlink, until it reads the result. A component that exists but
    /// isn't a symlink fails the read with `EINVAL`, and libc checks that a directory that the path
    /// leaves with `..` exists, with a stat or with `access`.
    ///
    /// Only the seccomp layer sends these reads, stats and `access` requests of components, so
    /// this accepts them only under the seccomp layer.
    pub async fn expect_path_lookup(&mut self, path: &Path, resolved: &Path, exists: bool) {
        let error = |errno| ResponseError::from(io::Error::from_raw_os_error(errno));
        let reads_components = self.layer != Layer::Preload;
        loop {
            match self.recv().await {
                ClientMessage::FileRequest(FileRequest::Xstat(XstatRequest {
                    path: Some(stated),
                    fd: None,
                    follow_symlink: true,
                })) if stated == resolved => {
                    let response = exists
                        .then(|| XstatResponse {
                            metadata: Default::default(),
                        })
                        .ok_or_else(|| error(libc::ENOENT));
                    self.send(DaemonMessage::File(FileResponse::Xstat(response)))
                        .await;
                    break;
                }
                ClientMessage::FileRequest(FileRequest::Xstat(XstatRequest {
                    path: Some(component),
                    fd: None,
                    ..
                })) if reads_components && path.starts_with(&component) => {
                    let metadata = MetadataInternal {
                        mode: S_IFDIR | 0o755,
                        ..Default::default()
                    };
                    self.send(DaemonMessage::File(FileResponse::Xstat(Ok(
                        XstatResponse { metadata },
                    ))))
                    .await;
                }
                ClientMessage::FileRequest(FileRequest::Access(AccessFileRequest {
                    pathname: component,
                    ..
                })) if reads_components && path.starts_with(&component) => {
                    self.send(DaemonMessage::File(FileResponse::Access(Ok(
                        AccessFileResponse {},
                    ))))
                    .await;
                }
                ClientMessage::FileRequest(FileRequest::ReadLink(ReadLinkFileRequest {
                    path: component,
                })) if reads_components
                    && (path.starts_with(&component) || resolved.starts_with(&component)) =>
                {
                    let errno = if component == resolved && !exists {
                        libc::ENOENT
                    } else {
                        libc::EINVAL
                    };
                    self.send(DaemonMessage::File(FileResponse::ReadLink(Err(error(
                        errno,
                    )))))
                    .await;
                    if component == resolved {
                        break;
                    }
                }
                other => panic!("expected a lookup of {}, got {other:?}", path.display()),
            }
        }
    }

    /// Consume messages from the codec and return the first non-xstat message.
    ///
    /// A stat of a file that the test has set up, or has seen the app create, gets that file's
    /// metadata, see [`Self::files`]. Every other stat gets the metadata of a regular file.
    pub async fn consume_xstats(&mut self) -> ClientMessage {
        self.try_consume_xstats()
            .await
            .expect("intproxy connection closed")
    }

    /// Like [`Self::consume_xstats`], but gives [`None`] once the intproxy is gone.
    pub async fn try_consume_xstats(&mut self) -> Option<ClientMessage> {
        loop {
            let message = self.try_recv().await?;
            let ClientMessage::FileRequest(FileRequest::Xstat(XstatRequest { path, fd, .. })) =
                &message
            else {
                break Some(message);
            };

            let file = match (path, fd) {
                (Some(path), _) => Some(RemoteFile::Path(path.clone())),
                (None, Some(fd)) => Some(RemoteFile::Fd(*fd)),
                (None, None) => None,
            };
            let metadata = file
                .and_then(|file| self.files.get(&file))
                .copied()
                .unwrap_or(MetadataInternal {
                    mode: S_IFREG,
                    ..Default::default()
                });
            self.send(DaemonMessage::File(FileResponse::Xstat(Ok(
                XstatResponse { metadata },
            ))))
            .await;
        }
    }

    /// Receives the next message after the stats that only the seccomp layer sends, which
    /// [`Self::consume_xstats`] answers. The seccomp layer stats a path before it opens it, to learn
    /// the file type, and after it makes a directory, to check the directory's mode.
    ///
    /// The `LD_PRELOAD` layer sends no such stats, so under it, this returns a stat like any other
    /// message, and the caller's expectation fails on it.
    async fn recv_after_seccomp_stats(&mut self) -> ClientMessage {
        if self.layer == Layer::Preload {
            self.recv().await
        } else {
            self.consume_xstats().await
        }
    }

    /// Expects the reads of the remote `/etc/hostname` for the app's `gethostname`, and answers
    /// them with `foobar` and the remote descriptor `fd`.
    ///
    /// This receives the messages without [`Self::try_recv`], which would answer the seccomp
    /// layer's reads by itself.
    pub async fn expect_gethostname(&mut self, fd: u64) {
        assert_eq!(
            self.recv_any().await,
            Some(ClientMessage::FileRequest(FileRequest::Open(
                OpenFileRequest {
                    path: PathBuf::from("/etc/hostname"),
                    open_options: OpenOptionsInternal {
                        read: true,
                        ..Default::default()
                    },
                }
            )))
        );
        self.send(DaemonMessage::File(FileResponse::Open(Ok(
            OpenFileResponse { fd },
        ))))
        .await;

        let read = self.recv_any().await.expect("intproxy connection closed");
        let buffer_size = Self::expect_message_file_read(read, fd).await;
        let contents = b"foobar\n";
        let contents = contents
            .get(..buffer_size as usize)
            .unwrap_or(contents)
            .to_vec();
        self.answer_file_read(contents).await;

        assert_eq!(
            self.recv_any().await,
            Some(ClientMessage::FileRequest(FileRequest::Close(
                CloseFileRequest { fd }
            )))
        );
    }
}
