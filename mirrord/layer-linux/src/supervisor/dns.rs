//! The `LD_PRELOAD` layer resolves the names of `getaddrinfo` with the remote. A program that
//! resolves names without the libc functions that the `LD_PRELOAD` layer hooks, like a Go program
//! without cgo, or a program linked statically against musl, sends its DNS queries to the
//! nameservers of `/etc/resolv.conf` itself. So when `feature.network.dns` is on, the program
//! reads a mocked `/etc/resolv.conf` instead ([`ResolvConf::mock`], see [`super::files`]). The
//! mock has the settings of the real file, which the supervisor reads and writes with the
//! `resolv-conf` crate, and a magic nameserver ([`magic_nameserver`]: `127.53.53.53`,
//! `127.53.53.54`, ...) in place of each real one. The mock lacks the options that the crate
//! doesn't know, like glibc's `strict-error`, so the program's resolver uses their defaults.
//!
//! # The real `resolv.conf`
//!
//! The supervisor reads the real `resolv.conf` again when it changes, because a VPN, for example,
//! replaces the file during a run. glibc does the same, and checks the file before each lookup. A
//! change replaces several things together: the real nameservers that the magic ones stand for,
//! the search domains, the mocked `resolv.conf`, and the nameservers whose traffic stays local
//! (see [`RealResolvConf`]).
//!
//! # Answers
//!
//! The name of a question is always fully qualified, because the resolver has already appended
//! the program's search domains: `db` arrives as `db.example.internal.`, and then as `db.`, which
//! is also how a lookup of `db.` arrives. The server sends a name to the remote without the final
//! dot, so that the remote's resolver appends the pod's search domains, as it does to the names of
//! `getaddrinfo` in the `LD_PRELOAD` layer. The short names of the cluster, like `my-service` or
//! `my-service.namespace`, resolve only through these domains. So a lookup of `db.` may resolve to
//! `db.<namespace>.svc.cluster.local`, because the question can't tell it from the resolver's last
//! attempt for `db`. A name in one of the program's search domains keeps its final dot, because
//! the pod's search domains never apply to it: the resolver built it from a search domain, or the
//! program looks up a name of its own network.
//!
//! The program's search domains are those of `resolv.conf`, or those of `LOCALDOMAIN`, which
//! replace them for a process in glibc. The supervisor only knows the `LOCALDOMAIN` that the
//! program starts with, not the one of a process that changes it. So the filters of
//! `feature.network.dns` don't match the names with the domains of a changed `LOCALDOMAIN`
//! appended (see [`Resolver::goes_remote`]).
//!
//! A query doesn't carry the port that the program connects to, so the server checks the names
//! with the port 0, like the `LD_PRELOAD` layer checks those of a `getaddrinfo` without a service:
//! a filter of `feature.network.dns` with a port, like `db:5432`, never matches.

use std::{
    cell::RefCell,
    ffi::CString,
    fs::File,
    io::{self, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::fs::MetadataExt,
    },
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};

use anyhow::Context;
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use hickory_proto::{
    op::{Header, Message, MessageType, OpCode, Query},
    rr::{DNSClass, RecordType},
    serialize::binary::BinDecodable,
};
use itertools::Itertools;
use mirrord_config::{
    feature::network::{
        dns::{DnsConfig, DnsFilterConfig},
        filter::AddressFilter,
    },
    util::VecOrSingle,
};
use mirrord_layer_lib::{
    setup::{LayerSetup, SetupError},
    socket::dns_selector::DnsSelector,
};
use nix::{
    fcntl::{FcntlArg, SealFlag, fcntl},
    net::if_::if_nametoindex,
};
use resolv_conf::ScopedIp;
use rustix::fs::{MemfdFlags, memfd_create};
use tokio::{
    net::{TcpStream, UdpSocket},
    time::timeout,
};
use tokio_util::codec::{Framed, LengthDelimitedCodec};

#[cfg(test)]
mod tests;

/// The path of the real `resolv.conf`.
pub const RESOLV_CONF: &str = "/etc/resolv.conf";

/// The port of the nameservers.
pub const NAMESERVER_PORT: u16 = 53;

/// The maximum number of nameservers that the supervisor takes from `resolv.conf`. glibc's and
/// musl's `MAXNS` is the same, so the resolvers ignore any further nameserver.
const MAX_NAMESERVERS: usize = 3;

/// The magic nameserver that stands for the real nameserver `index` in the mocked `resolv.conf`.
///
/// It's a loopback address, so that the program's lookups fail right away when the supervisor
/// doesn't redirect a socket's traffic.
pub fn magic_nameserver(index: u8) -> SocketAddr {
    SocketAddr::new(
        Ipv4Addr::new(127, 53, 53, 53_u8.saturating_add(index)).into(),
        NAMESERVER_PORT,
    )
}

/// What the supervisor takes from the real `resolv.conf`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvConf {
    /// The content of the mocked `resolv.conf`, see the module's docs.
    pub mock: String,

    /// The real nameservers, at most [`MAX_NAMESERVERS`]. The mocked `resolv.conf` has
    /// [`magic_nameserver`]`(i)` in place of the nameserver `i`.
    pub upstream: Vec<SocketAddr>,

    /// The domains that the program's resolver appends to the names that it looks up, from the
    /// last `search` or `domain` line, as glibc takes them.
    pub search: Vec<String>,

    /// How long the server waits for the response of a real nameserver to a query that it
    /// forwards: twice the `timeout` option. Over TCP, the time covers the connect, the write and
    /// the read.
    ///
    /// The program's resolver waits up to `timeout` for a response (glibc waits up to 4/3 of it
    /// for the third nameserver). The resolver sends a new query for each of its `attempts`, and
    /// the server forwards each query anew, so the `attempts` option doesn't matter. A forward
    /// that waits less than the resolver would lose a slow nameserver's response, and a longer
    /// forward only holds its socket and its permit longer, because the resolver ignores a late
    /// response.
    pub forward_timeout: Duration,
}

impl ResolvConf {
    /// Reads the real `resolv.conf` at `path`, whose nameservers listen on `port`.
    fn read(path: &Path, port: u16) -> anyhow::Result<Self> {
        let content = match std::fs::read(path) {
            Ok(content) => content,
            // A missing file gives the defaults, as in glibc.
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => {
                return Err(error).with_context(|| format!("failed to read {}", path.display()));
            }
        };
        let conf = Self::parse(&content, port);
        tracing::info!(path = %path.display(), ?conf, "read the real resolv.conf");

        Ok(conf)
    }

    /// Parses the content of a real `resolv.conf` with the `resolv-conf` crate, as the
    /// `LD_PRELOAD` layer does. The crate skips the lines that it can't parse, like one that isn't
    /// UTF-8 or an option that it doesn't know, and the supervisor logs them.
    fn parse(real: &[u8], port: u16) -> Self {
        /// The largest `timeout` option that the resolvers take, in seconds, like glibc's
        /// `RES_MAXRETRANS`.
        const MAX_RESOLVER_TIMEOUT: u32 = 30;

        let (mut config, errors) = resolv_conf::Config::parse_with_errors(real);
        for error in errors {
            tracing::warn!(%error, "ignoring a part of resolv.conf");
        }

        let mut upstream = config
            .nameservers
            .iter()
            .filter_map(|nameserver| match nameserver {
                ScopedIp::V4(..) | ScopedIp::V6(_, None) => {
                    Some(SocketAddr::new(IpAddr::from(nameserver), port))
                }
                ScopedIp::V6(ip, Some(scope)) => {
                    let scope_id = scope
                        .parse::<u32>()
                        .ok()
                        .or_else(|| if_nametoindex(scope.as_str()).ok());
                    if scope_id.is_none() {
                        tracing::warn!(%nameserver, "ignoring a nameserver of an unknown interface");
                    }
                    Some(SocketAddrV6::new(*ip, port, 0, scope_id?).into())
                }
            })
            .collect_vec();

        // glibc uses the nameserver on `127.0.0.1` when the file lists none.
        if upstream.is_empty() {
            upstream.push(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port));
        }

        if upstream.len() > MAX_NAMESERVERS {
            tracing::warn!(
                ignored = ?upstream.get(MAX_NAMESERVERS..),
                "resolv.conf has more nameservers than the resolvers use"
            );
            upstream.truncate(MAX_NAMESERVERS);
        }

        let search = config.get_last_search_or_domain().cloned().collect_vec();
        // The server caps the `timeout` as the resolvers do, and waits at least a second.
        let timeout = config.timeout.clamp(1, MAX_RESOLVER_TIMEOUT);

        config.nameservers = (0..upstream.len())
            .map(|index| ScopedIp::from(magic_nameserver(index as u8).ip()))
            .collect();
        let mock = format!("# The resolv.conf of the mirrord seccomp layer.\n{config}");

        Self {
            mock,
            upstream,
            search,
            forward_timeout: Duration::from_secs(2 * u64::from(timeout)),
        }
    }

    /// Forwards the raw query with the id `id` to the real nameserver that the magic nameserver
    /// `index` stands for, over the `transport` that the query came over, and returns the response
    /// and the nameserver. Returns [`None`] when the forward fails, or when the configuration has
    /// no such nameserver.
    async fn forward(
        &self,
        index: usize,
        raw: &[u8],
        id: u16,
        transport: Transport,
    ) -> Option<(Vec<u8>, SocketAddr)> {
        let Some(&server) = self.upstream.get(index) else {
            tracing::debug!(index, "resolv.conf has no such nameserver");
            return None;
        };
        // The forward waits for the response with the query's id, and ignores the others.
        let exchange = async {
            match transport {
                Transport::Udp => {
                    let unspecified: SocketAddr = match server {
                        SocketAddr::V4(..) => (Ipv4Addr::UNSPECIFIED, 0).into(),
                        SocketAddr::V6(..) => (Ipv6Addr::UNSPECIFIED, 0).into(),
                    };
                    let socket = UdpSocket::bind(unspecified).await?;
                    socket.connect(server).await?;
                    socket.send(raw).await?;
                    // The response is received into the spare capacity, which needs no zeroing.
                    let mut buf = Vec::with_capacity(u16::MAX.into());
                    loop {
                        buf.clear();
                        let len = socket.recv_buf(&mut buf).await?;
                        if is_response_to(&buf, id) {
                            return Ok(buf);
                        }
                        tracing::debug!(%server, len, "ignoring a DNS response to another query");
                    }
                }
                Transport::Tcp => {
                    let stream = TcpStream::connect(server).await?;
                    let mut framed = Framed::new(stream, tcp_codec());
                    framed.send(Bytes::copy_from_slice(raw)).await?;
                    loop {
                        let response = framed
                            .next()
                            .await
                            .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))??;
                        if is_response_to(&response, id) {
                            return Ok(response.to_vec());
                        }
                        tracing::debug!(%server, "ignoring a DNS response to another query");
                    }
                }
            }
        };
        let result = timeout(self.forward_timeout, exchange)
            .await
            .unwrap_or_else(|_| {
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the nameserver didn't answer",
                ))
            });

        result
            .inspect_err(|error| {
                tracing::debug!(%error, %server, ?transport, "a forward to a nameserver failed")
            })
            .ok()
            .map(|response| (response, server))
    }
}

/// The real `resolv.conf`, which the supervisor reads again when it changes, see the module's
/// docs. The supervisor checks the file with a `stat` whenever it needs the configuration, like
/// glibc.
pub struct RealResolvConf {
    path: PathBuf,

    /// The port of the real nameservers.
    port: u16,

    /// Whether the program reads the mocked `resolv.conf`, which is created anew for each change.
    mocked: bool,

    /// The configuration from the latest version of the file.
    latest: RefCell<Rc<ResolvSnapshot>>,
}

/// What the supervisor took from a version of the real `resolv.conf`, see [`RealResolvConf`].
pub struct ResolvSnapshot {
    /// The version of the file, [`None`] when the file doesn't exist.
    stamp: Option<FileStamp>,

    pub conf: ResolvConf,

    /// The mocked `resolv.conf` of [`Self::conf`], when the program reads it.
    pub mock: Option<Rc<MockResolvConf>>,
}

/// The parts of the `stat` of a file that change when the file is replaced or written, which glibc
/// checks too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl FileStamp {
    /// The stamp of the file at `path`, with the symlinks followed, or [`None`] when the file
    /// doesn't exist.
    fn of(path: &Path) -> io::Result<Option<Self>> {
        match std::fs::metadata(path) {
            Ok(metadata) => Ok(Some(Self {
                dev: metadata.dev(),
                ino: metadata.ino(),
                size: metadata.size(),
                mtime: (metadata.mtime(), metadata.mtime_nsec()),
                ctime: (metadata.ctime(), metadata.ctime_nsec()),
            })),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
}

impl RealResolvConf {
    /// Reads the real `resolv.conf` at `path`, whose nameservers listen on `port`, and creates
    /// its mock when the program reads it (`mocked`).
    pub fn read(path: PathBuf, port: u16, mocked: bool) -> anyhow::Result<Self> {
        let stamp =
            FileStamp::of(&path).with_context(|| format!("failed to read {}", path.display()))?;
        let snapshot = Self::snapshot(&path, port, mocked, stamp)?;

        Ok(Self {
            path,
            port,
            mocked,
            latest: RefCell::new(Rc::new(snapshot)),
        })
    }

    /// Reads the version `stamp` of the file at `path`.
    fn snapshot(
        path: &Path,
        port: u16,
        mocked: bool,
        stamp: Option<FileStamp>,
    ) -> anyhow::Result<ResolvSnapshot> {
        let conf = ResolvConf::read(path, port)?;
        let mock = mocked
            .then(|| MockResolvConf::create(&conf.mock).map(Rc::new))
            .transpose()?;

        Ok(ResolvSnapshot { stamp, conf, mock })
    }

    /// The configuration from the latest version of the file. When the file changed since the
    /// last call, it's read again. When that fails, the previous configuration stays, until the
    /// file changes again.
    pub fn current(&self) -> Rc<ResolvSnapshot> {
        let mut latest = self.latest.borrow_mut();
        let stamp = match FileStamp::of(&self.path) {
            Ok(stamp) if stamp != latest.stamp => stamp,
            Ok(..) => return latest.clone(),
            Err(error) => {
                tracing::debug!(%error, path = %self.path.display(), "failed to check resolv.conf");
                return latest.clone();
            }
        };

        let snapshot = Self::snapshot(&self.path, self.port, self.mocked, stamp);
        *latest = Rc::new(snapshot.unwrap_or_else(|error| {
            tracing::warn!(error = %format_args!("{error:#}"), "keeping the previous resolv.conf");
            ResolvSnapshot {
                stamp,
                conf: latest.conf.clone(),
                mock: latest.mock.clone(),
            }
        }));

        latest.clone()
    }

    /// Whether `addr` is a real nameserver, whose traffic stays local, see [`super::net`].
    pub fn is_nameserver(&self, addr: SocketAddr) -> bool {
        addr.port() == self.port && self.current().conf.upstream.contains(&addr)
    }
}

/// The mocked `resolv.conf`, in a sealed memfd, which the supervisor opens for the program through
/// [`Self::path`], see [`super::files`]. A memfd leaves nothing behind when the supervisor is
/// killed, and the seals keep the program from changing it through `/proc/self/fd`.
pub struct MockResolvConf {
    /// The memfd, which stays open as long as the supervisor may open it for the program.
    _memfd: OwnedFd,

    /// `/proc/self/fd/<memfd>`, which only the supervisor opens.
    path: CString,
}

impl MockResolvConf {
    pub fn create(content: &str) -> io::Result<Self> {
        let memfd = memfd_create(
            c"mirrord-resolv.conf",
            MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
        )?;
        let mut file = File::from(memfd);
        file.write_all(content.as_bytes())?;
        let seals = SealFlag::F_SEAL_SEAL
            | SealFlag::F_SEAL_SHRINK
            | SealFlag::F_SEAL_GROW
            | SealFlag::F_SEAL_WRITE;
        fcntl(&file, FcntlArg::F_ADD_SEALS(seals))?;

        let memfd = OwnedFd::from(file);
        let path = CString::new(format!("/proc/self/fd/{}", memfd.as_raw_fd()))
            .expect("the path of a descriptor has no NUL byte");

        Ok(Self {
            _memfd: memfd,
            path,
        })
    }

    pub fn path(&self) -> &CString {
        &self.path
    }
}

/// The selector of `feature.network.dns`, with the names of its filters in lowercase and without
/// a final dot.
///
/// [`DnsSelector`] compares the names exactly, which suits the names that the `LD_PRELOAD` layer
/// gets from `getaddrinfo`. But DNS names are case-insensitive, and a filter like
/// `Printer.Example.` names the same host as `printer.example`. So the server checks the names of
/// the queries in the same form, see [`Resolver::goes_remote`].
fn normalized_selector(dns: &DnsConfig) -> Result<DnsSelector, SetupError> {
    let normalize = |filters: &VecOrSingle<String>| {
        let filters = filters
            .iter()
            .map(|filter| match filter.parse::<AddressFilter>() {
                Ok(AddressFilter::Name(name, port)) => {
                    let name = name.trim_end_matches('.').to_ascii_lowercase();
                    // A name of dots alone would become empty, and the filter would then match
                    // only by its port.
                    if name.is_empty() {
                        filter.clone()
                    } else {
                        AddressFilter::Name(name, port).to_string()
                    }
                }
                _ => filter.clone(),
            })
            .collect();
        VecOrSingle::Multiple(filters)
    };
    let mut dns = dns.clone();
    dns.filter = match &dns.filter {
        Some(DnsFilterConfig::Local(filters)) => Some(DnsFilterConfig::Local(normalize(filters))),
        Some(DnsFilterConfig::Remote(filters)) => Some(DnsFilterConfig::Remote(normalize(filters))),
        None => None,
    };

    DnsSelector::try_from(&dns)
}

/// The codec of DNS over TCP, whose messages have a 2-byte length prefix (RFC 1035 4.2.2).
fn tcp_codec() -> LengthDelimitedCodec {
    LengthDelimitedCodec::builder()
        .length_field_length(2)
        .max_frame_length(u16::MAX.into())
        .new_codec()
}

/// The transport that a query came over.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Transport {
    Udp,
    Tcp,
}

/// What the endpoints of the server share.
struct ServerState {
    /// The selector of `feature.network.dns`, see [`normalized_selector`].
    selector: DnsSelector,

    /// The real `resolv.conf`, with the real nameservers that the magic ones stand for, the
    /// program's search domains, and the timeout of the forwards.
    resolv_conf: Rc<RealResolvConf>,

    /// The search domains of the program's `LOCALDOMAIN`, see the module's docs.
    local_domain: Vec<String>,
}

impl ServerState {
    /// The program's search domains with the configuration `conf`, in lowercase and without the
    /// final dot, see the module's docs.
    fn search_domains(&self, conf: &ResolvConf) -> Vec<String> {
        conf.search
            .iter()
            .chain(&self.local_domain)
            .map(|domain| domain.trim_end_matches('.').to_ascii_lowercase())
            .filter(|domain| !domain.is_empty())
            .collect()
    }
}

/// Answers the queries to the magic nameservers.
struct Resolver {
    /// The configuration, whose `feature.network.dns` decides which names go to the remote.
    setup: &'static LayerSetup,

    state: Rc<ServerState>,
}

impl Resolver {
    /// Returns the question of the query when the remote answers it: a single question of an
    /// address whose name goes to the remote, see [`Self::goes_remote`]. `search` holds the
    /// program's search domains, see [`ServerState::search_domains`].
    fn remote_question<'a>(&self, query: &'a Message, search: &[String]) -> Option<&'a Query> {
        if query.metadata.op_code != OpCode::Query {
            return None;
        }
        let [question] = query.queries.as_slice() else {
            return None;
        };
        if !matches!(question.query_type(), RecordType::A | RecordType::AAAA)
            || !matches!(question.query_class(), DNSClass::IN | DNSClass::ANY)
        {
            return None;
        }

        let name = question.name().to_ascii();

        self.goes_remote(name.strip_suffix('.').unwrap_or(&name), search)
            .then_some(question)
    }

    /// Whether `feature.network.dns` sends `name` to the remote, as the `LD_PRELOAD` layer decides
    /// for the names of `getaddrinfo`, see [`DnsSelector::check_query`]. The server checks the
    /// names with the port 0, see the module's docs.
    ///
    /// DNS names are case-insensitive, and a query of a fully qualified name may end with a dot,
    /// so the server checks the name in lowercase and without the final dot, against the filters
    /// in the same form, see [`normalized_selector`].
    ///
    /// A filter also matches a name with one of the program's search domains (`search`, see
    /// [`ServerState::search_domains`]) appended. The program's resolver appends these domains to
    /// the names that it looks up, but the `LD_PRELOAD` layer gets the names without them. For
    /// example, with `local: ["printer"]` and `search home.lan`, the query of `printer.home.lan`
    /// stays local.
    ///
    /// [`DnsSelector::check_query`]: mirrord_layer_lib::socket::dns_selector::DnsSelector::check_query
    fn goes_remote(&self, name: &str, search: &[String]) -> bool {
        if !self.setup.remote_dns_enabled() {
            return false;
        }

        let name = name.trim_end_matches('.').to_ascii_lowercase();
        let selector = &self.state.selector;
        let stripped = search.iter().filter_map(|domain| {
            name.strip_suffix(domain.as_str())?
                .strip_suffix('.')
                .filter(|stripped| !stripped.is_empty())
        });
        let mut remote = std::iter::once(name.as_str())
            .chain(stripped)
            .map(|name| selector.check_query(name, 0).is_ok());
        // A `remote` filter sends what it matches to the remote, and the others keep what they
        // match local.
        match &self.setup.layer_config().feature.network.dns.filter {
            Some(DnsFilterConfig::Remote(..)) => remote.any(|remote| remote),
            _ => remote.all(|remote| remote),
        }
    }
}

/// The name that the server sends to the remote for the program's `name`, which has no final dot:
/// with the final dot when the name is in one of the program's search domains (`search`, see
/// [`ServerState::search_domains`]), and without it otherwise, so that the remote's resolver
/// appends the pod's search domains, see the module's docs.
fn remote_node(name: &str, search: &[String]) -> String {
    let lowercase = name.to_ascii_lowercase();
    let absolute = search.iter().any(|domain| {
        lowercase
            .strip_suffix(domain.as_str())
            .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
    });

    if absolute {
        format!("{name}.")
    } else {
        name.to_owned()
    }
}

/// Whether the raw message is a response with the given id.
fn is_response_to(raw: &[u8], id: u16) -> bool {
    Header::from_bytes(raw).is_ok_and(|header| {
        header.metadata.id == id && header.metadata.message_type == MessageType::Response
    })
}
