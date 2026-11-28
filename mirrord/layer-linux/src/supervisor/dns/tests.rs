#![allow(clippy::indexing_slicing)]

use core::assert_matches;
use std::{
    net::{TcpListener as StdTcpListener, TcpStream as StdTcpStream},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::Instant,
};

use hickory_proto::rr::Name;
use mirrord_config::{LayerConfig, MIRRORD_LAYER_INTPROXY_ADDR, config::ConfigContext};
use mirrord_intproxy_protocol::{
    LayerId, LayerToProxyMessage, LocalMessage, ProcessInfo, ProxyToLayerMessage,
    codec::{SyncDecoder, SyncEncoder},
};
use mirrord_layer_lib::{debugger_ports::DebuggerPorts, socket::get_hostname_for_ip};
use mirrord_protocol::{
    RemoteResult,
    dns::{DnsLookup, LookupRecord},
};
use rstest::rstest;
use tokio::{io::Interest, net::TcpSocket, task::LocalSet};

use super::*;

/// The name that the fake intproxy resolves.
pub(super) const REMOTE_NAME: &str = "remote.test";

/// The address of [`REMOTE_NAME`].
pub(super) const REMOTE_IP: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);

/// The address that the fake nameserver answers every A query with.
const UPSTREAM_IP: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 7);

#[test]
fn resolv_conf_parsing() {
    let real = b"# comment\n; other comment\nnameserver 127.0.0.53\n  nameserver ::1 \n\
                nameserver fe80::1%1\nnameserver bogus\noptions edns0 trust-ad strict-error\n\
                search home example.org\ndomain home.lan\nsortlist 130.155.160.0\n";
    let conf = ResolvConf::parse(real, 53);
    // The mock leaves out the options that the `resolv-conf` crate doesn't know, like
    // `strict-error`.
    assert_eq!(
        conf.mock,
        "# The resolv.conf of the mirrord seccomp layer.\nnameserver 127.53.53.53\n\
         nameserver 127.53.53.54\nnameserver 127.53.53.55\nsearch home example.org\n\
         domain home.lan\nsortlist 130.155.160.0/255.255.255.0\noptions edns0\noptions trust-ad\n"
    );
    assert_eq!(
        conf.upstream,
        vec![
            "127.0.0.53:53".parse().unwrap(),
            "[::1]:53".parse().unwrap(),
            SocketAddr::V6(SocketAddrV6::new("fe80::1".parse().unwrap(), 53, 0, 1)),
        ]
    );
    // Of the `search` and `domain` lines, the last one sets the search domains, as in glibc.
    assert_eq!(conf.search, vec!["home.lan".to_owned()]);
    assert_eq!(conf.forward_timeout, Duration::from_secs(10));

    let conf = ResolvConf::parse(b"search foo\n", 5353);
    assert_eq!(
        conf.mock,
        "# The resolv.conf of the mirrord seccomp layer.\nnameserver 127.53.53.53\nsearch foo\n"
    );
    assert_eq!(conf.upstream, vec!["127.0.0.1:5353".parse().unwrap()]);
    assert_eq!(conf.search, vec!["foo".to_owned()]);
}

/// A forward waits for twice the resolver's `timeout`. The last `timeout` option sets the value,
/// and the server caps the value as glibc does.
#[rstest]
#[case::twice_the_timeout(b"options timeout:20 attempts:1\n", 40)]
#[case::last_value(b"options timeout:20\noptions timeout:3\n", 6)]
#[case::capped(b"options timeout:100\n", 60)]
#[case::at_least_a_second(b"options timeout:0\n", 2)]
#[case::default(b"options timeout:bogus\n", 10)]
fn forward_timeout(#[case] real: &[u8], #[case] seconds: u64) {
    assert_eq!(
        ResolvConf::parse(real, 53).forward_timeout.as_secs(),
        seconds
    );
}

/// A line that isn't UTF-8, like a comment in another encoding, doesn't keep the other lines
/// from being read.
#[test]
fn resolv_conf_not_utf8() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("resolv.conf");
    std::fs::write(
        &path,
        b"# caf\xe9\n; \xff\nnameserver 10.0.0.1\nsearch a\xffb\noptions timeout:1\n",
    )
    .unwrap();
    let conf = ResolvConf::read(&path, 53).unwrap();
    assert_eq!(conf.upstream, vec!["10.0.0.1:53".parse().unwrap()]);
    assert!(conf.search.is_empty());
    assert_eq!(
        conf.mock,
        "# The resolv.conf of the mirrord seccomp layer.\nnameserver 127.53.53.53\noptions timeout:1\n"
    );
}

/// The supervisor keeps only the first 3 nameservers, because the resolvers use 3 at most.
#[test]
fn too_many_nameservers() {
    let real = b"nameserver 1.1.1.1\nnameserver 1.1.1.2\nnameserver 1.1.1.3\nnameserver 1.1.1.4\n";
    let conf = ResolvConf::parse(real, 53);
    assert_eq!(conf.upstream.len(), MAX_NAMESERVERS);
    assert_eq!(conf.mock.matches("nameserver").count(), MAX_NAMESERVERS);
}

#[test]
fn mocked_resolv_conf_is_sealed() {
    let mock = MockResolvConf::create("nameserver 127.53.53.53\n").unwrap();
    let path = mock.path().to_str().unwrap();
    assert_eq!(
        std::fs::read_to_string(path).unwrap(),
        "nameserver 127.53.53.53\n"
    );
    let error = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|mut file| file.write_all(b"nameserver 10.0.0.1\n"))
        .unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EPERM), "{error}");
}

fn no_records(code: u16) -> ResponseError {
    ResponseError::DnsLookup(DnsLookupError {
        kind: ResolveErrorKindInternal::NoRecordsFound(code),
    })
}

/// Returns the setup of the configuration with `feature.network.dns.filter` and `enabled`,
/// leaked like the supervisor's. A test must call it before it starts a thread, because it sets
/// an environment variable.
pub(super) fn setup(filter: Option<DnsFilterConfig>, enabled: bool) -> &'static LayerSetup {
    let mut config = LayerConfig::resolve(&mut ConfigContext::default())
        .expect("the default configuration resolves");
    config.feature.network.dns.filter = filter;
    config.feature.network.dns.enabled = enabled;
    // SAFETY: nextest runs each test in a process of its own, and the test sets the variable
    // before it starts any thread.
    unsafe { std::env::set_var(MIRRORD_LAYER_INTPROXY_ADDR, "127.0.0.1:1") };
    let setup = LayerSetup::new(config, DebuggerPorts::from_env(), false)
        .expect("the configuration is valid");
    Box::leak(Box::new(setup))
}

fn remote_filter(name: &str) -> Option<DnsFilterConfig> {
    Some(DnsFilterConfig::Remote(VecOrSingle::Single(
        name.to_owned(),
    )))
}

/// The answer of the fake intproxy to a lookup, or [`None`] when the fake never answers the
/// lookup.
pub(super) type Answer = Option<RemoteResult<DnsLookup>>;

/// The default answers of the fake intproxy: [`REMOTE_NAME`] resolves to [`REMOTE_IP`] and has
/// no IPv6 address, and no other name exists.
pub(super) fn default_answer(request: &GetAddrInfoRequestV2) -> Answer {
    Some(match request.family {
        _ if !request.node.eq_ignore_ascii_case(REMOTE_NAME) => Err(no_records(3)),
        AddressFamily::Ipv6Only => Err(no_records(0)),
        _ => Ok(DnsLookup(vec![LookupRecord {
            name: format!("{REMOTE_NAME}."),
            ip: REMOTE_IP.into(),
        }])),
    })
}

/// Returns a client of a fake intproxy, which answers the lookups with `answer`, and the number
/// of lookups that the fake got.
pub(super) fn proxy_with(
    deadline: Duration,
    answer: impl Fn(&GetAddrInfoRequestV2) -> Answer + Send + 'static,
) -> (ProxyClient, Arc<AtomicUsize>) {
    let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
    let ours = StdTcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (theirs, _) = listener.accept().unwrap();
    let lookups = Arc::new(AtomicUsize::new(0));

    let counter = lookups.clone();
    thread::spawn(move || {
        let mut decoder =
            SyncDecoder::<LocalMessage<LayerToProxyMessage>, _>::new(theirs.try_clone().unwrap());
        let mut encoder = SyncEncoder::<LocalMessage<ProxyToLayerMessage>, _>::new(theirs);
        while let Ok(Some(LocalMessage { message_id, inner })) = decoder.receive() {
            let inner = match inner {
                LayerToProxyMessage::NewSession(..) => ProxyToLayerMessage::NewSession(LayerId(1)),
                LayerToProxyMessage::GetAddrInfo(request) => {
                    counter.fetch_add(1, Ordering::Relaxed);
                    let Some(result) = answer(&request) else {
                        continue;
                    };
                    ProxyToLayerMessage::GetAddrInfo(GetAddrInfoResponse(result))
                }
                other => panic!("unexpected request {other:?}"),
            };
            encoder.send(&LocalMessage { message_id, inner }).unwrap();
            encoder.flush().unwrap();
        }
    });

    let (client, connection) = ProxyClient::new(ours, deadline);
    let process_info = ProcessInfo {
        pid: 1,
        parent_pid: 0,
        name: "test".to_owned(),
        cmdline: vec![],
        loaded: true,
    };
    connection.spawn(process_info, |_| {}).unwrap();
    (client, lookups)
}

/// A client of a fake intproxy with the [default answers](default_answer). Without `lookups`,
/// the fake never answers a lookup.
fn proxy(lookups: bool, deadline: Duration) -> ProxyClient {
    proxy_with(deadline, move |request| {
        lookups.then(|| default_answer(request)).flatten()
    })
    .0
}

/// Starts a fake nameserver, which answers every query with an A record of [`UPSTREAM_IP`], over
/// UDP and TCP on the same port, and returns its address. Over UDP, the fake first sends a
/// response with another id.
async fn fake_upstream() -> SocketAddr {
    let (udp, tcp, addr) = loop {
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = udp.local_addr().unwrap();
        if let Ok(tcp) = TcpListener::bind(addr).await {
            break (udp, tcp, addr);
        }
    };
    fn answer(raw: &[u8]) -> Vec<u8> {
        let query = Message::from_vec(raw).unwrap();
        let mut response = response_to(&query, ResponseCode::NoError);
        response.add_answer(Record::from_rdata(
            query.queries[0].name().clone(),
            60,
            RData::A(rdata::A(UPSTREAM_IP)),
        ));
        response.to_vec().unwrap()
    }
    tokio::spawn(async move {
        let mut buf = vec![0; 65535];
        loop {
            tokio::select! {
                Ok((len, peer)) = udp.recv_from(&mut buf) => {
                    let mut stray = answer(&buf[..len]);
                    stray[0] ^= 0xff;
                    udp.send_to(&stray, peer).await.unwrap();
                    udp.send_to(&answer(&buf[..len]), peer).await.unwrap();
                }
                Ok((stream, _)) = tcp.accept() => {
                    tokio::spawn(async move {
                        let mut framed = Framed::new(stream, tcp_codec());
                        let query = framed.next().await.unwrap().unwrap();
                        framed.send(Bytes::from(answer(&query))).await.unwrap();
                    });
                }
            }
        }
    });
    addr
}

/// An address where nothing listens.
pub(super) fn dead_upstream() -> SocketAddr {
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    socket.local_addr().unwrap()
}

/// Writes `content` to `path`, and returns it as the real `resolv.conf`, whose nameservers
/// listen on `port`. The test must keep the file.
fn real_resolv_conf(path: &Path, content: &str, port: u16) -> Rc<RealResolvConf> {
    std::fs::write(path, content).unwrap();
    Rc::new(RealResolvConf::read(path.to_owned(), port, true).unwrap())
}

/// A path in a directory that the test never removes.
pub(super) fn kept_path(name: &str) -> PathBuf {
    let dir = Box::leak(Box::new(tempfile::tempdir().unwrap()));
    dir.path().join(name)
}

/// Returns a real `resolv.conf` with the nameservers of `upstream` and the further lines
/// `extra`. The nameservers must listen on the same port, because `resolv.conf` can't set the
/// port of a nameserver.
pub(super) fn resolv_conf_of(upstream: &[SocketAddr], extra: &str) -> Rc<RealResolvConf> {
    let port = upstream[0].port();
    assert!(upstream.iter().all(|upstream| upstream.port() == port));
    let mut content: String = upstream
        .iter()
        .map(|upstream| format!("nameserver {}\n", upstream.ip()))
        .collect();
    content.push_str(extra);
    real_resolv_conf(&kept_path("resolv.conf"), &content, port)
}

/// A server for the nameservers of `upstream`, see [`resolv_conf_of`].
fn server(setup: &'static LayerSetup, upstream: &[SocketAddr]) -> DnsServer {
    let dns = &setup.layer_config().feature.network.dns;
    DnsServer::bind(resolv_conf_of(upstream, ""), PathBuf::new(), dns, None).unwrap()
}

/// An endpoint of a running server, which answers the test's sockets, because the test admits
/// them in [`DnsClients`].
#[derive(Clone)]
struct TestEndpoint {
    addr: SocketAddr,
    clients: Rc<DnsClients>,
}

impl TestEndpoint {
    /// A UDP socket whose queries the server answers.
    async fn udp_client(&self) -> UdpSocket {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let local = socket.local_addr().unwrap();
        self.clients
            .admit(local.port().into(), NetProtocol::Datagrams, local);
        socket
    }

    /// Connects `socket`, whose queries the server answers.
    async fn connect(&self, socket: TcpSocket) -> TcpStream {
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let local = socket.local_addr().unwrap();
        self.clients
            .admit(local.port().into(), NetProtocol::Stream, local);
        socket.connect(self.addr).await.unwrap()
    }
}

/// The endpoints of a magic nameserver of a running server.
struct TestRoute {
    magic: SocketAddr,
    udp: TestEndpoint,
    tcp: TestEndpoint,
}

/// Starts `server`, and returns the routes of its nameservers, in order.
fn spawn(server: DnsServer, proxy: ProxyClient, setup: &'static LayerSetup) -> Vec<TestRoute> {
    let redirection = server.redirection().unwrap();
    tokio::task::spawn_local(server.run(proxy, setup));
    let endpoint = |addr| TestEndpoint {
        addr,
        clients: redirection.clients.clone(),
    };
    redirection
        .routes
        .iter()
        .map(|route| TestRoute {
            magic: route.magic,
            udp: endpoint(route.udp),
            tcp: endpoint(route.tcp),
        })
        .collect()
}

/// Starts a server for the nameservers of `upstream`, and returns their routes, in order.
fn spawn_server(
    proxy: ProxyClient,
    setup: &'static LayerSetup,
    upstream: &[SocketAddr],
) -> Vec<TestRoute> {
    spawn(server(setup, upstream), proxy, setup)
}

/// A query of `name`, with EDNS and the payload size `edns` when it's set.
fn query_with(name: &str, qtype: RecordType, id: u16, edns: Option<u16>) -> Vec<u8> {
    let mut message = Message::query();
    message.metadata.id = id;
    message.metadata.recursion_desired = true;
    message.add_query(Query::query(Name::from_ascii(name).unwrap(), qtype));
    message.edns = edns.map(|payload| {
        let mut edns = Edns::new();
        edns.set_max_payload(payload);
        edns
    });
    message.to_vec().unwrap()
}

fn query(name: &str, qtype: RecordType, id: u16) -> Vec<u8> {
    query_with(name, qtype, id, Some(512))
}

async fn ask_udp_raw(server: &TestEndpoint, raw: &[u8]) -> Vec<u8> {
    let socket = server.udp_client().await;
    socket.send_to(raw, server.addr).await.unwrap();
    let mut buf = vec![0; 65535];
    let len = timeout(Duration::from_secs(5), socket.recv(&mut buf))
        .await
        .unwrap()
        .unwrap();
    buf.truncate(len);
    buf
}

async fn ask_udp(server: &TestEndpoint, raw: &[u8]) -> Message {
    Message::from_vec(&ask_udp_raw(server, raw).await).unwrap()
}

/// Sends all the queries on one connection before it reads the responses, and returns them
/// sorted by id.
async fn ask_tcp(server: &TestEndpoint, raws: &[Vec<u8>]) -> Vec<Message> {
    let stream = server.connect(TcpSocket::new_v4().unwrap()).await;
    let mut framed = Framed::new(stream, tcp_codec());
    for raw in raws {
        framed.send(Bytes::copy_from_slice(raw)).await.unwrap();
    }
    let mut responses = Vec::new();
    for _ in raws {
        let response = framed.next().await.unwrap().unwrap();
        responses.push(Message::from_vec(&response).unwrap());
    }
    responses.sort_by_key(|message| message.metadata.id);
    responses
}

fn answers(message: &Message) -> Vec<RData> {
    message
        .answers
        .iter()
        .map(|record| record.data.clone())
        .collect()
}

/// With `remote: ["remote.test"]`, the remote resolves the addresses of `remote.test`, and the
/// server forwards the other queries to the real nameserver.
#[tokio::test]
async fn serves_remote_and_forwarded() {
    LocalSet::new()
        .run_until(async {
            let setup = setup(remote_filter(REMOTE_NAME), true);
            // The first nameserver is dead, and the second one answers. Both listen on the same port,
            // because `resolv.conf` can't set the port of a nameserver.
            let answering = fake_upstream().await;
            let dead = SocketAddr::new(Ipv4Addr::new(127, 0, 0, 2).into(), answering.port());
            let upstream = [dead, answering];
            let routes = spawn_server(proxy(true, Duration::from_secs(5)), setup, &upstream);
            assert_eq!(routes[0].magic, magic_nameserver(0));
            assert_eq!(routes[1].magic, magic_nameserver(1));
            let udp = &routes[1].udp;
            let tcp = &routes[1].tcp;
            let remote = RData::A(rdata::A(REMOTE_IP));
            let forwarded = RData::A(rdata::A(UPSTREAM_IP));

            // DNS names are case-insensitive, and the answer has the name of the question.
            let response = ask_udp(udp, &query("ReMoTe.TeSt.", RecordType::A, 1)).await;
            assert_eq!(response.metadata.id, 1);
            assert_eq!(response.metadata.message_type, MessageType::Response);
            assert_eq!(response.metadata.response_code, ResponseCode::NoError);
            assert!(response.metadata.recursion_desired && response.metadata.recursion_available);
            assert!(!response.metadata.truncation);
            assert_eq!(response.queries[0].name().to_ascii(), "ReMoTe.TeSt.");
            assert_eq!(answers(&response), vec![remote.clone()]);
            assert_eq!(response.answers[0].name.to_ascii(), "ReMoTe.TeSt.");
            assert_eq!(u64::from(response.answers[0].ttl), REMOTE_TTL.as_secs());
            assert_eq!(
                get_hostname_for_ip(REMOTE_IP.into()).as_deref(),
                Some("ReMoTe.TeSt")
            );

            // The remote has no IPv6 address, so the server answers with an empty NOERROR.
            let response = ask_udp(udp, &query("remote.test", RecordType::AAAA, 2)).await;
            assert_eq!(response.metadata.response_code, ResponseCode::NoError);
            assert!(response.answers.is_empty());

            // The remote resolves only addresses, so the server forwards an MX query.
            let response = ask_udp(udp, &query("remote.test", RecordType::MX, 3)).await;
            assert_eq!(answers(&response), vec![forwarded.clone()]);

            // The server resolves remotely on every magic nameserver, including the magic nameserver
            // that stands for a dead nameserver.
            let response = ask_udp(&routes[0].udp, &query("remote.test", RecordType::A, 4)).await;
            assert_eq!(answers(&response), vec![remote.clone()]);

            // The server forwards a query over UDP, and ignores the fake's first response, which has
            // another id.
            let response = ask_udp(udp, &query("example.com.", RecordType::A, 5)).await;
            assert_eq!(response.metadata.id, 5);
            assert_eq!(answers(&response), vec![forwarded.clone()]);

            // The test sends several queries on one TCP connection before it reads the first response.
            let responses = ask_tcp(
                tcp,
                &[
                    query("remote.test", RecordType::A, 10),
                    query("remote.test", RecordType::AAAA, 11),
                    query("example.com", RecordType::A, 12),
                ],
            )
            .await;
            assert_eq!(answers(&responses[0]), vec![remote]);
            assert!(responses[1].answers.is_empty());
            assert_eq!(answers(&responses[2]), vec![forwarded]);

            // A query that doesn't parse, but has an id, gets FORMERR.
            let response = ask_udp(udp, &[0x12, 0x34, 0x01, 0x00, 0xff]).await;
            assert_eq!(response.metadata.id, 0x1234);
            assert_eq!(response.metadata.response_code, ResponseCode::FormErr);
        })
        .await;
}

/// A standard query without exactly one question gets `FORMERR`. The server doesn't forward the
/// query, because the forward could send a name that goes remote to the real nameserver.
#[tokio::test]
async fn a_query_without_one_question_gets_formerr() {
    LocalSet::new()
        .run_until(async {
            let setup = setup(remote_filter(REMOTE_NAME), true);
            let upstream = fake_upstream().await;
            let routes = spawn_server(proxy(true, Duration::from_secs(5)), setup, &[upstream]);

            let mut message = Message::query();
            message.metadata.id = 1;
            message.add_query(Query::query(
                Name::from_ascii("example.com.").unwrap(),
                RecordType::A,
            ));
            message.add_query(Query::query(
                Name::from_ascii(REMOTE_NAME).unwrap(),
                RecordType::A,
            ));
            let response = ask_udp(&routes[0].udp, &message.to_vec().unwrap()).await;
            assert_eq!(response.metadata.id, 1);
            assert_eq!(response.metadata.response_code, ResponseCode::FormErr);
            assert!(response.answers.is_empty());

            message.metadata.id = 2;
            message.queries.clear();
            let responses = ask_tcp(&routes[0].tcp, &[message.to_vec().unwrap()]).await;
            assert_eq!(responses[0].metadata.response_code, ResponseCode::FormErr);
        })
        .await;
}

/// When the real nameserver is dead, the server doesn't answer a UDP query, so that the resolver
/// fails over, and answers a TCP query with `SERVFAIL`.
#[tokio::test]
async fn dead_nameserver() {
    LocalSet::new()
        .run_until(async {
            let setup = setup(remote_filter(REMOTE_NAME), true);
            let routes = spawn_server(
                proxy(true, Duration::from_secs(5)),
                setup,
                &[dead_upstream()],
            );

            let socket = routes[0].udp.udp_client().await;
            socket
                .send_to(&query("example.com", RecordType::A, 7), routes[0].udp.addr)
                .await
                .unwrap();
            let mut buf = vec![0; 65535];
            assert!(
                timeout(Duration::from_millis(500), socket.recv(&mut buf))
                    .await
                    .is_err(),
                "no response expected over UDP"
            );

            let responses =
                ask_tcp(&routes[0].tcp, &[query("example.com", RecordType::A, 8)]).await;
            assert_eq!(responses[0].metadata.response_code, ResponseCode::ServFail);
            assert_eq!(responses[0].queries.len(), 1);
        })
        .await;
}

/// Returns a client of a fake intproxy that resolves `name` to `count` IPv4 addresses from
/// `10.0.0.0/8`, and the number of lookups that the fake got.
fn many_addresses(name: &'static str, count: u32) -> (ProxyClient, Arc<AtomicUsize>) {
    proxy_with(Duration::from_secs(5), move |request| {
        if !request.node.eq_ignore_ascii_case(name) {
            return Some(Err(no_records(3)));
        }
        let records = (0..count)
            .map(|index| LookupRecord {
                name: name.to_owned(),
                ip: Ipv4Addr::from(0x0a00_0000 + index).into(),
            })
            .collect();
        Some(Ok(DnsLookup(records)))
    })
}

/// When [`MAX_QUERIES`] queries are in progress, over either transport, a further TCP query gets
/// `SERVFAIL` right away.
#[tokio::test]
async fn query_limit() {
    LocalSet::new()
        .run_until(async {
            let setup = setup(None, true);
            let deadline = Duration::from_secs(5);
            let (proxy, lookups) = proxy_with(deadline, |_| None);
            let routes = spawn_server(proxy, setup, &[dead_upstream()]);

            let socket = routes[0].udp.udp_client().await;
            let lookups_ref = &lookups;
            let started = |count| async move {
                while lookups_ref.load(Ordering::Relaxed) < count {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            for id in 0..MAX_QUERIES {
                let name = format!("name-{id}.test");
                socket
                    .send_to(&query(&name, RecordType::A, id as u16), routes[0].udp.addr)
                    .await
                    .unwrap();
                // The test sends the queries in batches that fit in the server's receive buffer.
                if id % 32 == 31 {
                    timeout(Duration::from_secs(3), started(id + 1))
                        .await
                        .unwrap();
                }
            }

            let started = Instant::now();
            let responses = ask_tcp(&routes[0].tcp, &[query("other.test", RecordType::A, 1)]).await;
            assert_eq!(responses[0].metadata.response_code, ResponseCode::ServFail);
            assert!(
                started.elapsed() < deadline / 2,
                "answered after {:?}",
                started.elapsed()
            );
            assert_eq!(lookups.load(Ordering::Relaxed), MAX_QUERIES);
        })
        .await;
}

/// The server closes the connection of a TCP client that stops reading, once the server can't
/// write a response within the write timeout.
#[tokio::test]
async fn tcp_write_timeout() {
    LocalSet::new()
        .run_until(async {
            let setup = setup(None, true);
            // Each response has about 64 KiB.
            let (proxy, _) = many_addresses("big.test", 4000);
            let mut server = server(setup, &[dead_upstream()]);
            server.state.tcp_write_timeout = Duration::from_millis(300);
            let routes = spawn(server, proxy, setup);

            let socket = TcpSocket::new_v4().unwrap();
            socket.set_recv_buffer_size(4096).unwrap();
            let stream = routes[0].tcp.connect(socket).await;
            let mut framed = Framed::new(stream, tcp_codec());
            // The responses add up to about 25 MiB, far more than the buffers of the connection hold.
            for id in 0..400 {
                framed
                    .send(Bytes::from(query("big.test", RecordType::A, id)))
                    .await
                    .unwrap();
            }

            // The server closes the connection with queries that it didn't read, so the kernel resets it.
            let ready = timeout(
                Duration::from_secs(5),
                framed.get_ref().ready(Interest::ERROR),
            )
            .await
            .expect("the server should close the connection")
            .unwrap();
            assert!(ready.is_error());
        })
        .await;
}

/// The server drops the queries of the sockets that the supervisor didn't redirect to it, such
/// as the sockets of another process, and closes their connections. The server answers a socket
/// from the call that admits the socket until the call that forgets it.
#[tokio::test]
async fn answers_only_its_clients() {
    LocalSet::new()
        .run_until(async {
            let setup = setup(None, true);
            let routes = spawn_server(
                proxy(true, Duration::from_secs(5)),
                setup,
                &[dead_upstream()],
            );
            let endpoint = &routes[0].udp;
            let raw = query(REMOTE_NAME, RecordType::A, 1);
            let mut buf = vec![0; 65535];

            let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            socket.send_to(&raw, endpoint.addr).await.unwrap();
            let received = timeout(Duration::from_millis(500), socket.recv(&mut buf)).await;
            assert!(received.is_err(), "no response expected");

            let stream = TcpStream::connect(routes[0].tcp.addr).await.unwrap();
            let mut framed = Framed::new(stream, tcp_codec());
            // The server may close the connection before the write.
            let _ = framed.send(Bytes::copy_from_slice(&raw)).await;
            let read = timeout(Duration::from_secs(5), framed.next())
                .await
                .expect("the server should close the connection");
            assert_matches!(read, None | Some(Err(..)), "no response expected");

            let cookie = 7;
            let local = socket.local_addr().unwrap();
            endpoint
                .clients
                .admit(cookie, NetProtocol::Datagrams, local);
            socket.send_to(&raw, endpoint.addr).await.unwrap();
            let len = timeout(Duration::from_secs(5), socket.recv(&mut buf))
                .await
                .unwrap()
                .unwrap();
            let response = Message::from_vec(&buf[..len]).unwrap();
            assert_eq!(answers(&response), vec![RData::A(rdata::A(REMOTE_IP))]);

            endpoint.clients.forget(cookie);
            socket.send_to(&raw, endpoint.addr).await.unwrap();
            let received = timeout(Duration::from_millis(500), socket.recv(&mut buf)).await;
            assert!(received.is_err(), "no response expected");
        })
        .await;
}

/// When the real `resolv.conf` changes, the magic nameservers stand for its new nameservers,
/// including the magic nameservers that stood for none. The new search domains apply, and the
/// program reads a new mock, while the previous mock stays readable.
#[tokio::test]
async fn resolv_conf_changes() {
    LocalSet::new()
        .run_until(async {
            let filter = DnsFilterConfig::Local(VecOrSingle::Single("printer".to_owned()));
            let setup = setup(Some(filter), true);
            let answering = fake_upstream().await;
            let dead = SocketAddr::new(Ipv4Addr::new(127, 0, 0, 2).into(), answering.port());
            let path = kept_path("resolv.conf");
            let content = format!("nameserver {}\n", dead.ip());
            let resolv_conf = real_resolv_conf(&path, &content, answering.port());
            let dns = &setup.layer_config().feature.network.dns;
            let server = DnsServer::bind(resolv_conf.clone(), PathBuf::new(), dns, None).unwrap();
            let routes = spawn(server, proxy(true, Duration::from_secs(5)), setup);
            let forwarded = vec![RData::A(rdata::A(UPSTREAM_IP))];

            // Without a search domain, the name goes to the remote, which doesn't know it.
            let response =
                ask_udp(&routes[0].udp, &query("printer.home.lan", RecordType::A, 1)).await;
            assert_eq!(response.metadata.response_code, ResponseCode::NXDomain);
            // The second magic nameserver stands for no real nameserver, so the server drops its
            // queries, as a dead nameserver would.
            let socket = routes[1].udp.udp_client().await;
            let raw = query("printer", RecordType::A, 2);
            socket.send_to(&raw, routes[1].udp.addr).await.unwrap();
            let mut buf = vec![0; 65535];
            let received = timeout(Duration::from_millis(500), socket.recv(&mut buf)).await;
            assert!(received.is_err(), "no response expected");
            assert!(!resolv_conf.is_nameserver(answering));
            let previous = resolv_conf.current().mock.clone().unwrap();

            // The test replaces the file by renaming another file over it, as a VPN does.
            let new = path.with_extension("new");
            let content = format!(
                "search home.lan\nnameserver {}\nnameserver {}\n",
                answering.ip(),
                answering.ip()
            );
            std::fs::write(&new, content).unwrap();
            std::fs::rename(&new, &path).unwrap();

            let response =
                ask_udp(&routes[0].udp, &query("printer.home.lan", RecordType::A, 3)).await;
            assert_eq!(answers(&response), forwarded);
            let response = ask_udp(&routes[1].udp, &query("printer", RecordType::A, 4)).await;
            assert_eq!(answers(&response), forwarded);
            assert!(resolv_conf.is_nameserver(answering));

            let read =
                |mock: &MockResolvConf| std::fs::read_to_string(mock.path().to_str().unwrap());
            let mock = resolv_conf.current().mock.clone().unwrap();
            assert_eq!(
                read(&mock).unwrap(),
                "# The resolv.conf of the mirrord seccomp layer.\nnameserver 127.53.53.53\n\
         nameserver 127.53.53.54\nsearch home.lan\n"
            );
            assert_eq!(
                read(&previous).unwrap(),
                "# The resolv.conf of the mirrord seccomp layer.\nnameserver 127.53.53.53\n"
            );
        })
        .await;
}

/// The server's warning to the user lists the filters of `feature.network.dns` that name a port,
/// and only those, because such a filter never matches a query.
#[test]
fn filters_with_ports_are_reported() {
    let list = |names: &[&str]| {
        VecOrSingle::Multiple(names.iter().map(|name| (*name).to_owned()).collect())
    };
    let with_ports = setup(
        Some(DnsFilterConfig::Remote(list(&["db:5432", "my-svc", ":53"]))),
        true,
    );
    let without_ports = setup(Some(DnsFilterConfig::Local(list(&["printer"]))), true);
    let upstream = [dead_upstream()];

    let warning = server(with_ports, &upstream)
        .port_filters_warning()
        .unwrap();
    assert!(warning.ends_with(": db:5432, :53"), "{warning}");
    assert_eq!(
        server(without_ports, &upstream).port_filters_warning(),
        None
    );
}
