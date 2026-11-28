//! The program's DNS: the supervisor's DNS server, which resolves the names that
//! `feature.network.dns` sends to the remote with the intproxy, and forwards the other queries to
//! the machine's nameservers.
//!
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
//! The server answers a query of an address (A or AAAA) with the remote when the DNS
//! configuration sends its name there (see [`Resolver::goes_remote`]). It sends a
//! `GetAddrInfoRequestV2`, and answers `SERVFAIL` when the lookup fails or misses its deadline. It
//! keeps the remote's answer for [`REMOTE_TTL`], the TTL of its records, including the answer that
//! a name doesn't exist, but not a failure. glibc, musl and Go don't cache answers, so otherwise
//! each of their lookups would be a remote request of its own. The queries of the same question
//! share the lookup while it runs, so that the resolver's retries of a slow lookup send no further
//! requests. The server records the addresses with the name of the question in the reverse
//! mapping that the `LD_PRELOAD` layer keeps (`REMOTE_DNS_REVERSE_MAPPING`), so that the
//! supervisor knows the name of an address that the program connects to (see the `selection`
//! module of [`super::net`]).
//!
//! The server answers `BADVERS` (RFC 6891 6.1.3) to a query of a name that goes remote when the
//! query has an EDNS version that the server doesn't support. Over UDP, an answer from the remote
//! that doesn't fit in the client's payload size keeps the records that fit, and gets the `TC`
//! flag, so that the resolver asks again over TCP (see [`Transport::max_response_len`]).
//!
//! The server forwards every other query verbatim to the real nameserver, including the queries of
//! other types for the names that go remote, because the remote only resolves addresses. The
//! `LD_PRELOAD` layer likewise leaves `res_query` and `getnameinfo` to the local resolver. The
//! server doesn't answer a UDP query whose forward fails, so that the resolver fails over as with
//! a dead nameserver. A standard query with more than one question gets `FORMERR`, because its
//! forward could send a name that goes remote to the real nameserver.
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
    cell::{RefCell, RefMut},
    collections::HashMap,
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
    time::{Duration, Instant},
};

use anyhow::Context;
use bytes::Bytes;
use futures::{
    FutureExt, SinkExt, StreamExt,
    future::{LocalBoxFuture, Shared},
};
use hickory_proto::{
    op::{Edns, Header, Message, MessageType, OpCode, Query, ResponseCode},
    rr::{DNSClass, RData, Record, RecordType, rdata},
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
    socket::{dns::reverse_dns::update_dns_reverse_mapping_bulk, dns_selector::DnsSelector},
};
use mirrord_protocol::{
    DnsLookupError, ResolveErrorKindInternal, ResponseError,
    dns::{AddressFamily, GetAddrInfoRequestV2, GetAddrInfoResponse, SockType},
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

use super::proxy::ProxyClient;

#[cfg(test)]
mod tests;

/// The path of the real `resolv.conf`.
pub const RESOLV_CONF: &str = "/etc/resolv.conf";

/// The port of the nameservers.
pub const NAMESERVER_PORT: u16 = 53;

/// The TTL of the records that the remote resolved, and how long the server keeps the remote's
/// answers. It's short, because the remote may resolve the name to other addresses later.
const REMOTE_TTL: Duration = Duration::from_secs(5);

/// The maximum number of remote lookups that the server keeps, see [`ServerState::lookups`]. Once
/// the server keeps this many, it drops the expired ones before it keeps a new one. When none of
/// them has expired, the server doesn't keep the new lookup, which then serves only its own query.
/// Without the limit, a program that looks up many names within [`REMOTE_TTL`] would make the map
/// grow without a bound, and with it the sweep of the expired lookups for each new one.
const MAX_LOOKUPS: usize = 1024;

/// The maximum number of nameservers that the supervisor takes from `resolv.conf`. glibc's and
/// musl's `MAXNS` is the same, so the resolvers ignore any further nameserver.
const MAX_NAMESERVERS: usize = 3;

/// The UDP payload size that the server's own responses advertise with EDNS.
const EDNS_PAYLOAD: u16 = 1232;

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

impl Transport {
    /// The maximum length in bytes of a response to `query` over the transport
    /// (RFC 1035 4.2, RFC 6891 6.2.5).
    ///
    /// Over UDP, that is the payload size that the client advertises with EDNS, at least 512 and
    /// at most the server's own [`EDNS_PAYLOAD`], or 512 without EDNS. Over TCP, it's what the
    /// length prefix allows.
    fn max_response_len(self, query: &Message) -> usize {
        match (self, &query.edns) {
            (Self::Tcp, _) => u16::MAX.into(),
            (Self::Udp, None) => 512,
            (Self::Udp, Some(edns)) => edns.max_payload().clamp(512, EDNS_PAYLOAD).into(),
        }
    }
}

/// How the server answered a query, for the logs.
#[derive(derive_more::Display)]
enum Outcome {
    /// The server answered with the remote, with this response code.
    #[display("resolved remotely, {_0}")]
    Remote(ResponseCode),

    /// The server forwarded the query to this nameserver.
    #[display("forwarded to {_0}")]
    Forwarded(SocketAddr),

    /// The forward of the query failed.
    #[display("the forward failed")]
    ForwardFailed,
}

/// The result of a remote lookup: the addresses, or the response code of the failure.
type LookupResult = Result<Vec<IpAddr>, ResponseCode>;

/// A remote lookup, which the queries of the same question share.
type SharedLookup = Shared<LocalBoxFuture<'static, LookupResult>>;

/// A remote lookup of a question, in progress or done, see [`ServerState::lookups`].
struct Lookup {
    result: SharedLookup,

    /// The time at which the server stops using the result of the lookup. [`None`] while the lookup
    /// runs.
    expires: Option<Instant>,
}

impl Lookup {
    fn is_expired(&self, now: Instant) -> bool {
        self.expires.is_some_and(|expires| expires <= now)
    }
}

/// What the endpoints of the server share.
struct ServerState {
    /// The remote lookups, by the name that the server sends to the remote (see [`remote_node`]),
    /// in lowercase, and the type of the question. A lookup serves the queries of the same
    /// question while it runs, and its result serves them for [`Self::remote_ttl`]. The server
    /// doesn't keep a failure (`SERVFAIL`), so the next query of the question looks the name up
    /// again.
    lookups: RefCell<HashMap<(String, RecordType), Lookup>>,

    /// The selector of `feature.network.dns`, see [`normalized_selector`].
    selector: DnsSelector,

    /// The real `resolv.conf`, with the real nameservers that the magic ones stand for, the
    /// program's search domains, and the timeout of the forwards.
    resolv_conf: Rc<RealResolvConf>,

    /// The search domains of the program's `LOCALDOMAIN`, see the module's docs.
    local_domain: Vec<String>,

    /// How long the server keeps the remote's answers, and the TTL of their records, see
    /// [`REMOTE_TTL`].
    remote_ttl: Duration,
}

impl ServerState {
    fn lookups(&self) -> RefMut<'_, HashMap<(String, RecordType), Lookup>> {
        self.lookups.borrow_mut()
    }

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

    /// Looks up `node`, the name of the question `key`, with the remote, and returns the addresses
    /// of the question's type. Keeps the result in [`Self::lookups`] for [`Self::remote_ttl`], or
    /// removes the lookup when it failed.
    async fn lookup_remotely(
        self: Rc<Self>,
        proxy: ProxyClient,
        key: (String, RecordType),
        node: String,
    ) -> LookupResult {
        let family = match key.1 {
            RecordType::A => AddressFamily::Ipv4Only,
            _ => AddressFamily::Ipv6Only,
        };
        let request = GetAddrInfoRequestV2 {
            node: node.clone(),
            service_port: 0,
            family,
            socktype: SockType::Any,
            flags: 0,
            protocol: 0,
        };

        let result = match proxy.request_in_time(request).await {
            Ok(GetAddrInfoResponse(Ok(lookup))) => Ok(lookup
                .0
                .into_iter()
                .map(|record| record.ip)
                .filter(|ip| ip.is_ipv4() == (family == AddressFamily::Ipv4Only))
                .collect()),
            Ok(GetAddrInfoResponse(Err(error))) => {
                tracing::debug!(node, %error, "the remote failed to resolve a name");
                // The agent passes the code of the remote nameserver's response. `NOERROR` means
                // that the name exists, but has no records of the type. Codes other than
                // `NXDOMAIN`, like `SERVFAIL` or `REFUSED`, don't say that the name doesn't exist,
                // so the server answers them with `SERVFAIL`.
                Err(match error {
                    ResponseError::DnsLookup(DnsLookupError {
                        kind: ResolveErrorKindInternal::NoRecordsFound(0),
                    }) => ResponseCode::NoError,
                    ResponseError::DnsLookup(DnsLookupError {
                        kind: ResolveErrorKindInternal::NoRecordsFound(3),
                    }) => ResponseCode::NXDomain,
                    _ => ResponseCode::ServFail,
                })
            }
            Err(error) => {
                tracing::warn!(node, %error, "the remote lookup of a name failed");
                Err(ResponseCode::ServFail)
            }
        };

        let mut lookups = self.lookups();
        if result == Err(ResponseCode::ServFail) {
            lookups.remove(&key);
        } else if let Some(lookup) = lookups.get_mut(&key) {
            lookup.expires = Some(Instant::now() + self.remote_ttl);
        }

        result
    }
}

/// Answers the queries to the magic nameservers.
struct Resolver {
    proxy: ProxyClient,

    /// The configuration, whose `feature.network.dns` decides which names go to the remote.
    setup: &'static LayerSetup,

    state: Rc<ServerState>,
}

impl Resolver {
    /// Returns the response to the raw query to the magic nameserver `index`, or [`None`] when
    /// the query gets no response.
    async fn handle(&self, raw: &[u8], transport: Transport, index: usize) -> Option<Vec<u8>> {
        let query = match Message::from_vec(raw) {
            Ok(query) => query,
            Err(error) => {
                // The server answers only what looks like a query, because an answer to a
                // response could start a loop.
                let (Some(&[id_high, id_low]), Some(&flags)) = (raw.first_chunk(), raw.get(2))
                else {
                    tracing::debug!(%error, "dropping a short DNS message");
                    return None;
                };
                if flags & 0x80 != 0 {
                    tracing::debug!(%error, "dropping a DNS response that doesn't parse");
                    return None;
                }
                tracing::debug!(%error, "a DNS query doesn't parse, answering FORMERR");
                let id = u16::from_be_bytes([id_high, id_low]);
                let op_code = OpCode::from_u8((flags >> 3) & 0x0f);
                return encode(&Message::error_msg(id, op_code, ResponseCode::FormErr));
            }
        };
        if query.metadata.message_type != MessageType::Query {
            tracing::debug!(id = query.metadata.id, "dropping a DNS response");
            return None;
        }
        // Nameservers answer a standard query with one question only, and the forward of one with
        // more could disclose a name that goes remote to the real nameserver.
        if query.metadata.op_code == OpCode::Query && query.queries.len() != 1 {
            tracing::debug!(
                id = query.metadata.id,
                questions = query.queries.len(),
                "a DNS query doesn't have one question, answering FORMERR"
            );
            return encode(&response_to(&query, ResponseCode::FormErr));
        }

        let snapshot = self.state.resolv_conf.current();
        let search = self.state.search_domains(&snapshot.conf);
        let (response, outcome) = match self.remote_question(&query, &search) {
            // The server's responses have the EDNS version 0, the only one that it supports.
            Some(..) if query.edns.as_ref().is_some_and(|edns| edns.version() > 0) => {
                let code = ResponseCode::BADVERS;
                (encode(&response_to(&query, code)), Outcome::Remote(code))
            }
            Some(question) => {
                let response = self.resolve_remotely(&query, question, &search).await;
                let code = response.metadata.response_code;
                let max_len = transport.max_response_len(&query);
                (encode_within(response, max_len), Outcome::Remote(code))
            }
            None => match snapshot
                .conf
                .forward(index, raw, query.metadata.id, transport)
                .await
            {
                Some((response, server)) => (Some(response), Outcome::Forwarded(server)),
                // The server doesn't answer, like a dead nameserver, so that the resolver fails
                // over to the next one.
                None if transport == Transport::Udp => (None, Outcome::ForwardFailed),
                None => (
                    encode(&response_to(&query, ResponseCode::ServFail)),
                    Outcome::ForwardFailed,
                ),
            },
        };

        let question = query.queries.first();
        tracing::debug!(
            name = %question.map(|question| question.name().to_ascii()).unwrap_or_default(),
            qtype = %question.map(|question| question.query_type().to_string()).unwrap_or_default(),
            ?transport,
            id = query.metadata.id,
            "DNS query: {outcome}",
        );

        response
    }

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

    /// Resolves an address query with the remote, see [`Self::lookup`]. `search` holds the
    /// program's search domains, see [`ServerState::search_domains`].
    async fn resolve_remotely(
        &self,
        query: &Message,
        question: &Query,
        search: &[String],
    ) -> Message {
        let name = question.name().to_ascii();
        let name = name.strip_suffix('.').unwrap_or(&name);
        let node = remote_node(name, search);
        let (ips, ttl) = match self.lookup(name, node, question.query_type()).await {
            Ok(answer) => answer,
            Err(code) => return response_to(query, code),
        };

        // The TTL is rounded up, so that a resolver that caches the answer doesn't keep it longer
        // than the server.
        let ttl =
            u32::try_from(ttl.as_secs() + u64::from(ttl.subsec_nanos() > 0)).unwrap_or(u32::MAX);
        let mut response = response_to(query, ResponseCode::NoError);
        for ip in ips {
            let rdata = match ip {
                IpAddr::V4(ip) => RData::A(rdata::A(ip)),
                IpAddr::V6(ip) => RData::AAAA(rdata::AAAA(ip)),
            };
            // The records answer the question, whatever name the remote resolved it through,
            // because the resolvers drop the records of other names.
            response.add_answer(Record::from_rdata(question.name().clone(), ttl, rdata));
        }

        response
    }

    /// Looks up the addresses of `record_type` (A or AAAA) of the program's `name`, which has no
    /// final dot, by sending `node` to the remote (see [`remote_node`]). Shares the lookup of the
    /// same question that is in progress or done, if any, see [`ServerState::lookups`]. Returns
    /// the addresses and what's left of the time that the server keeps them, or the response code
    /// of the failure.
    ///
    /// Records the addresses with `name` in the reverse mapping, because the program connects to
    /// the addresses of the name that it asked for: when the remote resolves it through a CNAME,
    /// the record's name is the canonical one, which may mean nothing outside the cluster, like
    /// `backend.svc.cluster.local` for `api.example`. As in the `LD_PRELOAD` layer, the latest
    /// lookup of an address decides its name, even when the server answers the query with the
    /// result of a previous lookup.
    async fn lookup(
        &self,
        name: &str,
        node: String,
        record_type: RecordType,
    ) -> Result<(Vec<IpAddr>, Duration), ResponseCode> {
        let key = (node.to_ascii_lowercase(), record_type);
        let now = Instant::now();
        let (lookup, expires) = {
            let mut lookups = self.state.lookups();
            match lookups.get(&key) {
                Some(lookup) if !lookup.is_expired(now) => (lookup.result.clone(), lookup.expires),
                _ => {
                    if lookups.len() >= MAX_LOOKUPS {
                        lookups.retain(|_, lookup| !lookup.is_expired(now));
                    }
                    // The lookup runs in a task of its own, which keeps the result once it's done,
                    // even when the queries that wait for it are gone, like with a closed TCP
                    // connection.
                    let task = tokio::task::spawn_local(self.state.clone().lookup_remotely(
                        self.proxy.clone(),
                        key.clone(),
                        node,
                    ));
                    let result = task
                        .map(|result| result.unwrap_or(Err(ResponseCode::ServFail)))
                        .boxed_local()
                        .shared();
                    let lookup = Lookup {
                        result: result.clone(),
                        expires: None,
                    };
                    if lookups.len() < MAX_LOOKUPS || lookups.contains_key(&key) {
                        lookups.insert(key, lookup);
                    }
                    (result, None)
                }
            }
        };
        let ips = lookup.await?;
        let resolved = ips.iter().map(|&ip| (name.to_owned(), ip)).collect();
        update_dns_reverse_mapping_bulk(&resolved);

        let ttl = expires.map_or(self.state.remote_ttl, |expires| {
            expires.saturating_duration_since(Instant::now())
        });

        Ok((ips, ttl))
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

/// Encodes `response` in at most `max_len` bytes. When the encoded response is longer, the
/// response keeps only the answers that fit and gets the `TC` flag, as from a real nameserver. The
/// resolver then asks again over TCP, or takes the answers that fit.
fn encode_within(mut response: Message, max_len: usize) -> Option<Vec<u8>> {
    let encoded = encode(&response)?;
    if encoded.len() <= max_len {
        return Some(encoded);
    }

    response.metadata.truncation = true;
    // The answers have about the same size, so this truncation drops most of the answers that
    // don't fit in one step, and the loop drops the rest one by one.
    let fitting = response.answers.len() * max_len / encoded.len();
    response.answers.truncate(fitting);

    loop {
        let encoded = encode(&response)?;
        if encoded.len() <= max_len || response.answers.pop().is_none() {
            return Some(encoded);
        }
    }
}

/// Creates a response without records to the query, with its id, its question and its flags.
fn response_to(query: &Message, code: ResponseCode) -> Message {
    let mut response = Message::response(query.metadata.id, query.metadata.op_code);
    response.metadata.response_code = code;
    response.metadata.recursion_desired = query.metadata.recursion_desired;
    response.metadata.recursion_available = true;
    response.metadata.checking_disabled = query.metadata.checking_disabled;
    response.queries = query.queries.clone();
    if query.edns.is_some() {
        let mut edns = Edns::new();
        edns.set_max_payload(EDNS_PAYLOAD).set_version(0);
        response.edns = Some(edns);
    }

    response
}

fn encode(message: &Message) -> Option<Vec<u8>> {
    message
        .to_vec()
        .inspect_err(|error| tracing::error!(%error, "failed to encode a DNS response"))
        .ok()
}

/// Whether the raw message is a response with the given id.
fn is_response_to(raw: &[u8], id: u16) -> bool {
    Header::from_bytes(raw).is_ok_and(|header| {
        header.metadata.id == id && header.metadata.message_type == MessageType::Response
    })
}
