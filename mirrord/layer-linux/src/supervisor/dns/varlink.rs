//! The varlink endpoint of the DNS server, which the program reaches in place of
//! systemd-resolved's varlink socket ([`super::RESOLVED_SOCKET`]).
//!
//! glibc's `resolve` module of NSS doesn't send DNS queries, so the mocked `resolv.conf` has no
//! effect on it. It calls the `io.systemd.Resolve` interface of systemd-resolved over varlink
//! instead. A `hosts` line of `/etc/nsswitch.conf` like `files resolve [!UNAVAIL=return] dns`
//! turns the module on, and when the line has no `dns` module, only the `resolve` module resolves
//! the names that aren't in `/etc/hosts`. So when the program connects a socket to
//! systemd-resolved's socket, the supervisor connects the socket to this endpoint instead (see the
//! `outgoing` module of [`super::super::net`]).
//!
//! The endpoint answers a call of `ResolveHostname` itself when `feature.network.dns` sends the
//! call's name to the remote. It makes the same decisions as the DNS server
//! ([`Resolver::goes_remote`]), and shares the server's remote lookups and its records in the
//! reverse mapping ([`Resolver::lookup`]). It replies as systemd-resolved does: with the addresses,
//! with `NoSuchResourceRecord` when the name has no address of the family, or with `DNSError` and
//! the response code of the remote's failure, like 3 for `NXDOMAIN`.
//!
//! systemd-resolved doesn't append search domains to a name that ends with a dot, or to the name
//! of a call with `SD_RESOLVED_NO_SEARCH`. So such a name goes to the remote with a final dot, and
//! the remote's resolver doesn't append the pod's search domains either. A call with
//! `SD_RESOLVED_NO_CACHE` doesn't get the result of a finished remote lookup, but starts a new
//! one.
//!
//! The endpoint forwards the other calls verbatim to the real systemd-resolved, and forwards
//! systemd-resolved's replies back to the program. It opens one connection to systemd-resolved for
//! each connection of the program. The forwarded calls are:
//!
//! - the calls of `ResolveHostname` for the names that stay local, and for an address, because
//!   systemd-resolved answers an address without a lookup;
//! - the calls of `ResolveHostname` whose flags forbid the network or DNS
//!   ([`ResolvedFlags::NO_NETWORK`], or protocols without [`ResolvedFlags::DNS`]), because the
//!   remote's lookup would ignore these flags;
//! - the calls of the other methods, like `ResolveAddress` and `ResolveRecord`, because the remote
//!   only resolves names to addresses (the DNS server forwards the PTR queries for the same
//!   reason);
//! - the calls that the endpoint can't parse, so that systemd-resolved rejects them.
//!
//! The endpoint answers one call of a connection at a time, as systemd-resolved does.
//!
//! When systemd-resolved doesn't run, the endpoint closes the program's connection at the first
//! call that it would forward. glibc's `resolve` module treats the closed connection like a failed
//! connect to systemd-resolved: the lookup is `UNAVAIL`, and glibc goes on to the next module of
//! the `hosts` line. The supervisor connects the program to the endpoint even when
//! systemd-resolved doesn't run, so that the names that go to the remote resolve without
//! systemd-resolved.
//!
//! The endpoint listens on an abstract address that the kernel picks, so that it leaves no file
//! behind. Every process in the network namespace can connect to an abstract address, so the
//! endpoint only serves the connections whose peer credentials (`SO_PEERCRED`) are the
//! supervisor's. The program's connections have these credentials, because the supervisor connects
//! the program's sockets itself.
//!
//! Limitations:
//!
//! - `getpeername` of the program's socket gives the endpoint's address rather than
//!   systemd-resolved's path, and `SO_PEERCRED` gives the supervisor's credentials rather than
//!   systemd-resolved's.
//! - A process of the program in a network namespace of its own can't reach the abstract address,
//!   so its connects to systemd-resolved fail with `ECONNREFUSED`.
//! - The `resolve` module of systemd 247 and newer asks systemd-resolved over varlink. The older
//!   versions ask over D-Bus, which the supervisor doesn't redirect, so their lookups stay local.

use std::{
    io,
    net::IpAddr,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::net::UnixListener as StdUnixListener,
    },
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

use futures::future;
use hickory_proto::{op::ResponseCode, rr::RecordType};
use itertools::Itertools;
use nix::{
    sys::socket::{UnixAddr, bind as bind_socket},
    unistd::getpid,
};
use serde::Deserialize;
use serde_json::{Value, json};
use socket2::{Domain, Socket, Type};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::Semaphore,
    task::JoinSet,
};

use super::{Resolver, remote_node};

#[cfg(test)]
mod tests;

/// The method that the endpoint answers itself, see the module's docs.
const RESOLVE_HOSTNAME: &str = "io.systemd.Resolve.ResolveHostname";

bitflags::bitflags! {
    /// The `SD_RESOLVED_*` flags that the endpoint reads in a call or sets in a reply, with
    /// systemd's values.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct ResolvedFlags: u64 {
        /// The DNS protocol, `SD_RESOLVED_DNS`.
        const DNS = 1 << 0;

        /// All the protocols: DNS, and LLMNR and mDNS over IPv4 and IPv6,
        /// `SD_RESOLVED_PROTOCOLS_ALL`. A call without any of them may use all of them.
        const PROTOCOLS_ALL = 0x1f;

        /// Asks for a lookup of the name without the search domains, as if it ended with a dot,
        /// `SD_RESOLVED_NO_SEARCH`.
        const NO_SEARCH = 1 << 8;

        /// Asks for an answer that doesn't come from a cache, `SD_RESOLVED_NO_CACHE`.
        const NO_CACHE = 1 << 12;

        /// Asks for a lookup that doesn't use the network, `SD_RESOLVED_NO_NETWORK`.
        const NO_NETWORK = 1 << 15;
    }
}

/// Binds the endpoint to an abstract address that the kernel picks, see the module's docs. It
/// doesn't need a Tokio runtime.
pub(super) fn bind() -> io::Result<StdUnixListener> {
    let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
    // An address that holds only the family makes the kernel pick an abstract address (autobind,
    // see `unix(7)`).
    bind_socket(socket.as_raw_fd(), &UnixAddr::new_unnamed())?;
    socket.listen(libc::SOMAXCONN)?;
    socket.set_nonblocking(true)?;

    Ok(StdUnixListener::from(OwnedFd::from(socket)))
}

/// Serves the connections to the endpoint of `listener`, see the module's docs. It answers calls
/// with the decisions and the lookups of `resolver`, and forwards the other calls to
/// systemd-resolved's socket at `resolved`. It returns only when it can't register the listener
/// with the Tokio runtime.
///
/// It serves each connection in a task of its own, and dropping this future aborts the tasks.
pub(super) async fn serve(listener: StdUnixListener, resolver: Rc<Resolver>, resolved: PathBuf) {
    /// The maximum number of connections of the program to the endpoint at the same time. The
    /// endpoint closes any further connection, and glibc's `resolve` module treats the closed
    /// connection like a systemd-resolved that doesn't run.
    const MAX_CONNECTIONS: usize = 64;

    let listener = match UnixListener::from_std(listener) {
        Ok(listener) => listener,
        Err(error) => {
            tracing::error!(%error, "failed to register the varlink endpoint of the DNS server");
            return;
        }
    };

    let supervisor = getpid().as_raw();
    let resolved: Rc<Path> = resolved.into();
    let connections = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let mut tasks = JoinSet::new();

    tracing::info!(
        resolved = %resolved.display(),
        "the DNS server serves a varlink endpoint in place of systemd-resolved's socket"
    );

    loop {
        tokio::select! {
            result = listener.accept() => match result {
                Ok((stream, _)) => {
                    let peer = stream.peer_cred().ok().and_then(|cred| cred.pid());
                    if peer != Some(supervisor) {
                        tracing::debug!(?peer, "closing a varlink connection of another process");
                        continue;
                    }
                    let Ok(permit) = connections.clone().try_acquire_owned() else {
                        tracing::warn!("too many varlink connections, closing the new connection");
                        continue;
                    };
                    let resolver = resolver.clone();
                    let resolved = resolved.clone();
                    tasks.spawn_local(async move {
                        // The connection counts against `MAX_CONNECTIONS` until it closes.
                        let _permit = permit;
                        if let Err(error) = serve_connection(stream, &resolver, &resolved).await {
                            tracing::debug!(%error, "a varlink connection failed");
                        }
                    });
                }
                Err(error) => tracing::warn!(%error, "failed to accept a varlink connection"),
            },

            Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                if let Err(error) = result {
                    tracing::error!(%error, "a task of the varlink endpoint failed");
                }
            }
        }
    }
}

/// Serves a connection of the program, one call at a time, see the module's docs. It connects to
/// systemd-resolved at `resolved` at the first call that it forwards.
async fn serve_connection(
    stream: UnixStream,
    resolver: &Resolver,
    resolved: &Path,
) -> io::Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let mut real = None;

    while let Some(call) = read_message(&mut reader).await? {
        let forward = match Handling::of(&call, resolver) {
            Handling::Remote(lookup) => {
                let reply = lookup.resolve(resolver).await;
                write_message(&mut writer, &reply).await?;
                continue;
            }
            Handling::Forward(forward) => forward,
        };

        let real = match &mut real {
            Some(real) => real,
            slot @ None => match UnixStream::connect(resolved).await {
                Ok(stream) => slot.insert(BufReader::new(stream)),
                Err(error) => {
                    tracing::debug!(
                        %error,
                        resolved = %resolved.display(),
                        "failed to connect to systemd-resolved, closing the varlink connection"
                    );
                    return Ok(());
                }
            },
        };
        write_message(real.get_mut(), &call).await?;
        if forward.oneway {
            continue;
        }

        loop {
            // When systemd-resolved closes the connection, for example after a call that it
            // rejects, the endpoint closes the program's connection too.
            let Some(reply) = read_message(real).await? else {
                return Ok(());
            };
            write_message(&mut writer, &reply).await?;
            if !forward.more || !continues(&reply) {
                break;
            }
        }
    }

    Ok(())
}

/// Reads a message, a JSON object, without the NUL byte that ends it. Returns [`None`] when the
/// stream ends before the message starts.
async fn read_message(reader: &mut (impl AsyncBufRead + Unpin)) -> io::Result<Option<Vec<u8>>> {
    /// The longest message that the endpoint reads, from the program or from systemd-resolved,
    /// like sd-varlink's `VARLINK_BUFFER_MAX`.
    const MAX_MESSAGE: usize = 16 << 20;

    let mut message = Vec::new();
    reader
        .take(MAX_MESSAGE as u64)
        .read_until(0, &mut message)
        .await?;

    match message.pop() {
        None => Ok(None),
        Some(0) => Ok(Some(message)),
        Some(_) if message.len() + 1 == MAX_MESSAGE => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "a varlink message is too long",
        )),
        Some(_) => Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "a varlink message was cut off",
        )),
    }
}

/// Writes a message, followed by the NUL byte that ends it.
async fn write_message(writer: &mut (impl AsyncWrite + Unpin), message: &[u8]) -> io::Result<()> {
    let mut framed = Vec::with_capacity(message.len() + 1);
    framed.extend_from_slice(message);
    framed.push(0);

    writer.write_all(&framed).await
}

/// Whether the reply says that more replies to the call follow.
fn continues(reply: &[u8]) -> bool {
    #[derive(Deserialize)]
    struct Reply {
        #[serde(default)]
        continues: bool,
    }

    serde_json::from_slice::<Reply>(reply).is_ok_and(|reply| reply.continues)
}

/// A call of a method, see the varlink specification.
#[derive(Deserialize)]
struct MethodCall {
    method: String,

    #[serde(default)]
    parameters: Value,

    /// Whether the call gets no reply.
    #[serde(default)]
    oneway: bool,

    /// Whether the call gets replies until a reply without `continues`.
    #[serde(default)]
    more: bool,

    /// Whether the connection switches to another protocol after the reply.
    #[serde(default)]
    upgrade: bool,
}

/// The parameters of `ResolveHostname` that the endpoint uses. It ignores `ifindex`, the network
/// interface to resolve on, because the remote doesn't have the machine's network interfaces.
#[derive(Deserialize)]
struct ResolveHostname {
    name: String,

    /// The address family: `AF_INET`, `AF_INET6`, or `AF_UNSPEC` for both.
    family: Option<libc::c_int>,

    /// The `SD_RESOLVED_*` flags, see [`ResolvedFlags`].
    flags: Option<u64>,
}

/// How the endpoint handles a call of the program.
enum Handling {
    /// The endpoint resolves the call with the remote.
    Remote(RemoteLookup),

    /// The endpoint forwards the call to systemd-resolved.
    Forward(Forward),
}

/// A call that the endpoint forwards to systemd-resolved.
struct Forward {
    /// Whether the call gets no reply.
    oneway: bool,

    /// Whether the call gets replies until a reply without `continues`.
    more: bool,
}

/// A call of `ResolveHostname` that the endpoint resolves with the remote.
struct RemoteLookup {
    /// The name of the call, with a dot appended when the call has `SD_RESOLVED_NO_SEARCH`.
    name: String,

    /// The record types (A, AAAA) of the call's address family.
    record_types: &'static [RecordType],

    /// The program's search domains, see [`super::ServerState::search_domains`].
    search: Vec<String>,

    /// Whether the call may get the result of a finished remote lookup, which
    /// `SD_RESOLVED_NO_CACHE` forbids, see [`Resolver::lookup`].
    cached: bool,
}

impl Handling {
    /// How the endpoint handles the raw call, with the decisions of `resolver`, see the module's
    /// docs.
    fn of(raw: &[u8], resolver: &Resolver) -> Self {
        let Ok(call) = serde_json::from_slice::<MethodCall>(raw) else {
            return Self::Forward(Forward {
                oneway: false,
                more: false,
            });
        };

        let forward = Self::Forward(Forward {
            oneway: call.oneway,
            more: call.more,
        });
        if call.method != RESOLVE_HOSTNAME || call.oneway || call.upgrade {
            return forward;
        }
        let Ok(parameters) = serde_json::from_value::<ResolveHostname>(call.parameters) else {
            return forward;
        };

        let record_types: &'static [RecordType] = match parameters.family.unwrap_or(libc::AF_UNSPEC)
        {
            libc::AF_UNSPEC => &[RecordType::A, RecordType::AAAA],
            libc::AF_INET => &[RecordType::A],
            libc::AF_INET6 => &[RecordType::AAAA],
            _ => return forward,
        };
        let flags = ResolvedFlags::from_bits_retain(parameters.flags.unwrap_or(0));
        let protocols = flags & ResolvedFlags::PROTOCOLS_ALL;
        if flags.contains(ResolvedFlags::NO_NETWORK)
            || (!protocols.is_empty() && !protocols.contains(ResolvedFlags::DNS))
        {
            return forward;
        }

        let mut name = parameters.name;
        // An IPv6 address may have a `%<interface>` suffix.
        let address = name
            .split_once('%')
            .map_or(name.as_str(), |(address, _)| address);
        if name.trim_end_matches('.').is_empty() || address.parse::<IpAddr>().is_ok() {
            return forward;
        }

        let state = &resolver.state;
        let search = state.search_domains(&state.resolv_conf.current().conf);
        if !resolver.goes_remote(&name, &search) {
            return forward;
        }

        // Without the final dot, the remote's resolver would append the pod's search domains, see
        // `RemoteLookup::resolve`.
        if flags.contains(ResolvedFlags::NO_SEARCH) && !name.ends_with('.') {
            name.push('.');
        }

        Self::Remote(RemoteLookup {
            name,
            record_types,
            search,
            cached: !flags.contains(ResolvedFlags::NO_CACHE),
        })
    }
}

impl RemoteLookup {
    /// Resolves the name with the remote, and returns the reply that systemd-resolved would give,
    /// see the module's docs.
    async fn resolve(self, resolver: &Resolver) -> Vec<u8> {
        let (name, node) = match self.name.strip_suffix('.') {
            Some(name) => (name, self.name.clone()),
            None => (self.name.as_str(), remote_node(&self.name, &self.search)),
        };
        let lookups = self
            .record_types
            .iter()
            .map(|&record_type| resolver.lookup(name, node.clone(), record_type, self.cached));
        let mut addresses = Vec::new();
        let mut found = false;
        let mut failure = None;
        for result in future::join_all(lookups).await {
            match result {
                Ok((ips, _)) => {
                    found = true;
                    addresses.extend(ips);
                }
                // The name exists, but has no addresses of the type.
                Err(ResponseCode::NoError) => found = true,
                Err(code) => failure = failure.or(Some(code)),
            }
        }

        // As in systemd-resolved, when the lookup of one family finds the name, the failure of the
        // other family's lookup is ignored.
        let reply = if !addresses.is_empty() {
            let addresses = addresses
                .iter()
                .map(|ip| match ip {
                    IpAddr::V4(ip) => json!({"family": libc::AF_INET, "address": ip.octets()}),
                    IpAddr::V6(ip) => json!({"family": libc::AF_INET6, "address": ip.octets()}),
                })
                .collect_vec();
            let flags = ResolvedFlags::DNS.bits();
            json!({"parameters": {"addresses": addresses, "name": name, "flags": flags}})
        } else if let Some(code) = failure.filter(|_| !found) {
            json!({
                "error": "io.systemd.Resolve.DNSError",
                "parameters": {"rcode": u16::from(code)}
            })
        } else {
            json!({"error": "io.systemd.Resolve.NoSuchResourceRecord", "parameters": {}})
        };
        tracing::debug!(
            name = self.name,
            record_types = ?self.record_types,
            %reply,
            "varlink call: resolved remotely"
        );

        reply.to_string().into_bytes()
    }
}
