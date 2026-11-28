//! A local nameserver, which stands for the machine's nameserver in the DNS tests. The supervisor
//! reads a `resolv.conf` that points at it ([`Nameserver::resolv_conf`]), and forwards to it the
//! queries that stay local.
//!
//! The nameserver listens on UDP and TCP on the same port of `127.0.0.1`. It can't use port 53,
//! which needs privileges, so the supervisor takes the port of the nameservers from
//! `MIRRORD_LAYER_LINUX_NAMESERVER_PORT`. The nameserver answers the A queries of
//! [`LOCAL_HOSTNAME`] and [`REMOTE_HOSTNAME`] with addresses that the remote doesn't give, the
//! other queries of these names with no records, and the queries of other names with `NXDOMAIN`.
//! It records the name of every query, so that the tests see which names stayed local.
//!
//! A test can start a second nameserver at [`SECOND_IP`]. It listens on the same port as the first
//! one, because the supervisor takes one port for all the nameservers, and it does one of two
//! things:
//!
//! - it never answers the UDP queries that it receives, and comes first in the `resolv.conf`, so
//!   that the resolvers fail over to the first nameserver ([`Nameserver::start_after_silent`]);
//! - it answers over UDP like the first one, and comes only in a `resolv.conf` that the test
//!   writes later ([`Nameserver::start_with_spare`]).
//!
//! The supervisor forwards the calls to systemd-resolved to a socket in the nameserver's directory
//! ([`Nameserver::resolved_socket`]), where nothing listens unless a test starts a fake
//! systemd-resolved there. So on a machine whose NSS has the `resolve` module, glibc falls back to
//! the `dns` module, which queries the local nameserver, as if systemd-resolved didn't run.

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError},
    thread,
};

use hickory_proto::{
    op::{Message, MessageType, ResponseCode},
    rr::{RData, Record, RecordType, rdata},
};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, UdpSocket},
};

use super::REMOTE_HOSTNAME;

/// The environment variable that gives the supervisor the path of the machine's `resolv.conf`,
/// which the tests point at the `resolv.conf` of their nameserver.
pub const RESOLV_CONF_ENV: &str = "MIRRORD_LAYER_LINUX_RESOLV_CONF";

/// A name that only the local nameserver resolves, to [`LOCAL_IP`].
pub const LOCAL_HOSTNAME: &str = "local.test";

/// The address of [`LOCAL_HOSTNAME`], from TEST-NET-2.
pub const LOCAL_IP: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 7);

/// The search domain of [`Nameserver::resolv_conf`].
pub const SEARCH_DOMAIN: &str = "example.internal";

/// The address of the first nameserver.
pub const FIRST_IP: Ipv4Addr = Ipv4Addr::LOCALHOST;

/// The address of the second nameserver (see the module's docs), which is on loopback like the
/// first one.
pub const SECOND_IP: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);

/// What the second nameserver does (see the module's docs).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Second {
    /// There is no second nameserver.
    None,

    /// The second nameserver never answers, and comes first in the `resolv.conf`.
    Silent,

    /// The second nameserver answers, and the `resolv.conf` doesn't list it.
    Spare,
}

/// A query that a nameserver got.
struct Query {
    /// The name that the query asks for, in lowercase and without the final dot.
    name: String,

    /// Whether the query came over TCP.
    tcp: bool,

    /// The address of the nameserver.
    server: IpAddr,
}

/// A running nameserver, which stops with the test process.
pub struct Nameserver {
    address: SocketAddr,

    /// Every query so far.
    queries: Arc<Mutex<Vec<Query>>>,

    /// The directory that holds [`Self::resolv_conf`] and [`Self::resolved_socket`].
    dir: TempDir,
}

impl Nameserver {
    /// Starts a nameserver, and writes a `resolv.conf` for it with `options`.
    pub fn start(options: &str) -> Self {
        Self::start_with(options, Second::None)
    }

    /// Starts a nameserver like [`Self::start`], with a silent second nameserver that comes first
    /// in the `resolv.conf` (see the module's docs).
    pub fn start_after_silent(options: &str) -> Self {
        Self::start_with(options, Second::Silent)
    }

    /// Starts a nameserver like [`Self::start`], with a second nameserver that answers but that
    /// the `resolv.conf` doesn't list (see the module's docs).
    pub fn start_with_spare(options: &str) -> Self {
        Self::start_with(options, Second::Spare)
    }

    fn start_with(options: &str, second: Second) -> Self {
        let queries = Arc::<Mutex<Vec<Query>>>::default();
        let (address_tx, address_rx) = std::sync::mpsc::channel();

        let queries_clone = queries.clone();
        thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(serve(address_tx, queries_clone, second));
        });

        let address = address_rx.recv().unwrap();
        let nameserver = Self {
            address,
            queries,
            dir: tempfile::tempdir().expect("create the directory of the resolv.conf"),
        };
        let silent = if second == Second::Silent {
            format!("nameserver {SECOND_IP}\n")
        } else {
            String::new()
        };
        nameserver.write_resolv_conf(&format!(
            "# The resolv.conf of a test.\nsearch {SEARCH_DOMAIN}\noptions {options}\n\
             {silent}nameserver {FIRST_IP}\n"
        ));

        nameserver
    }

    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// The path of the `resolv.conf` whose nameserver is this one. The supervisor takes the
    /// nameserver's port from [`Self::env`].
    pub fn resolv_conf(&self) -> PathBuf {
        self.dir.path().join("resolv.conf")
    }

    /// Replaces [`Self::resolv_conf`] with one of `content` in a single rename, as a VPN does.
    pub fn write_resolv_conf(&self, content: &str) {
        let new = self.dir.path().join("resolv.conf.new");
        std::fs::write(&new, content).expect("write the resolv.conf");
        std::fs::rename(&new, self.resolv_conf()).expect("replace the resolv.conf");
    }

    /// The path of the socket that the supervisor takes as systemd-resolved's (see the module's
    /// docs).
    pub fn resolved_socket(&self) -> PathBuf {
        self.dir.path().join("io.systemd.Resolve")
    }

    /// The environment of the wrapper that points the supervisor at this nameserver, and at
    /// [`Self::resolved_socket`].
    pub fn env(&self) -> [(&'static str, String); 3] {
        /// The environment variable of the supervisor with the path of systemd-resolved's socket.
        const RESOLVED_SOCKET_ENV: &str = "MIRRORD_LAYER_LINUX_RESOLVED_SOCKET";

        /// The environment variable of the supervisor with the port of the machine's nameservers.
        const NAMESERVER_PORT_ENV: &str = "MIRRORD_LAYER_LINUX_NAMESERVER_PORT";

        [
            (RESOLV_CONF_ENV, self.resolv_conf().display().to_string()),
            (NAMESERVER_PORT_ENV, self.address.port().to_string()),
            (
                RESOLVED_SOCKET_ENV,
                self.resolved_socket().display().to_string(),
            ),
        ]
    }

    /// The name of every query so far.
    pub fn queries(&self) -> Vec<String> {
        self.queries_where(|_| true)
    }

    /// The name of every query over TCP so far.
    pub fn tcp_queries(&self) -> Vec<String> {
        self.queries_where(|query| query.tcp)
    }

    /// The name of every query so far to the nameserver at `server`.
    pub fn queries_to(&self, server: Ipv4Addr) -> Vec<String> {
        self.queries_where(|query| query.server == server)
    }

    fn queries_where(&self, filter: impl Fn(&Query) -> bool) -> Vec<String> {
        self.queries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|query| filter(query))
            .map(|query| query.name.clone())
            .collect()
    }
}

/// Serves the nameserver. Binds its UDP socket and its TCP listener on the same port, binds the
/// UDP socket of the second nameserver on that port too (see the module's docs), and answers the
/// queries that the sockets receive.
async fn serve(
    address_tx: std::sync::mpsc::Sender<SocketAddr>,
    queries: Arc<Mutex<Vec<Query>>>,
    second: Second,
) {
    let (udp, tcp, second_udp) = loop {
        let udp = UdpSocket::bind((FIRST_IP, 0)).await.unwrap();
        let port = udp.local_addr().unwrap().port();
        let Ok(tcp) = TcpListener::bind(udp.local_addr().unwrap()).await else {
            continue;
        };
        if second == Second::None {
            break (udp, tcp, None);
        }
        if let Ok(second_udp) = UdpSocket::bind((SECOND_IP, port)).await {
            break (udp, tcp, Some(second_udp));
        }
    };
    address_tx.send(udp.local_addr().unwrap()).unwrap();

    // The UDP sockets that answer.
    let mut answering = vec![Arc::new(udp)];
    if second == Second::Spare {
        answering.extend(second_udp.map(Arc::new));
    }
    for udp in answering {
        let queries = queries.clone();
        tokio::spawn(async move {
            let server = udp.local_addr().unwrap().ip();
            let mut buf = vec![0; 65535];
            while let Ok((len, peer)) = udp.recv_from(&mut buf).await {
                let query = buf.get(..len).unwrap_or_default();
                if let Some(response) = answer(query, false, server, &queries) {
                    let _ = udp.send_to(&response, peer).await;
                }
            }
        });
    }

    let server = IpAddr::from(FIRST_IP);
    while let Ok((mut stream, _)) = tcp.accept().await {
        let queries = queries.clone();
        tokio::spawn(async move {
            // DNS over TCP prefixes each message with its length.
            while let Ok(len) = stream.read_u16().await {
                let mut query = vec![0; len.into()];
                if stream.read_exact(&mut query).await.is_err() {
                    return;
                }
                let Some(response) = answer(&query, true, server, &queries) else {
                    return;
                };
                let mut frame = (response.len() as u16).to_be_bytes().to_vec();
                frame.extend(response);
                if stream.write_all(&frame).await.is_err() {
                    return;
                }
            }
        });
    }
}

/// Records a raw query that the nameserver at `server` got, and returns the response that the
/// module's docs describe. Returns [`None`] when the message isn't a query.
fn answer(raw: &[u8], tcp: bool, server: IpAddr, queries: &Mutex<Vec<Query>>) -> Option<Vec<u8>> {
    /// The address that the local nameserver gives for [`REMOTE_HOSTNAME`], which differs from
    /// the remote's.
    const LOCAL_REMOTE_IP: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 8);

    let query = Message::from_vec(raw).ok()?;
    if query.metadata.message_type != MessageType::Query {
        return None;
    }
    let question = query.queries.first()?;
    let name = question.name().to_ascii().to_ascii_lowercase();
    let name = name.trim_end_matches('.').to_owned();
    queries
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(Query {
            name: name.clone(),
            tcp,
            server,
        });

    let ip = match name.as_str() {
        LOCAL_HOSTNAME => Some(LOCAL_IP),
        REMOTE_HOSTNAME => Some(LOCAL_REMOTE_IP),
        _ => None,
    };
    let mut response = Message::response(query.metadata.id, query.metadata.op_code);
    response.metadata.recursion_desired = query.metadata.recursion_desired;
    response.metadata.recursion_available = true;
    response.queries = query.queries.clone();
    match ip {
        Some(ip) if question.query_type() == RecordType::A => {
            response.add_answer(Record::from_rdata(
                question.name().clone(),
                60,
                RData::A(rdata::A(ip)),
            ));
        }
        Some(..) => {}
        None => response.metadata.response_code = ResponseCode::NXDomain,
    }

    response.to_vec().ok()
}
