//! Which outgoing traffic goes through the remote, by the rules of the `LD_PRELOAD` layer for
//! `feature.network.outgoing`.
//!
//! A connection, or a datagram, to an address goes through the remote unless one of these keeps
//! it local, in this order:
//!
//! 1. `tcp` (streams) or `udp` (datagrams) is off;
//! 2. the address is a loopback or unspecified one, and `ignore_localhost` is on;
//! 3. the port is 0, or the address is a port of a debugger on localhost, other than 50000 and
//!    50001, which are common ports of sidecar containers, see
//!    [`LayerSetup::ignores_outgoing_port`];
//! 4. `filter` keeps it local, see [`OutgoingSelector::goes_remote`]. A `remote` filter resolves
//!    its hostnames with the remote DNS when `feature.network.dns` is on, and a `local` one with
//!    the local resolver, see [`Net::resolve`].
//!
//! A datagram that a send addresses to port 53 skips the rules 1 to 3, as in the `LD_PRELOAD`
//! layer, which sends these datagrams through the remote for the program's own DNS queries, even
//! with `udp` off, see [`Traffic::SendTo`]. The supervisor sends them through the remote only
//! while the filter traps the outgoing traffic, though: with `tcp` and `udp` off, and no
//! `unix_streams`, the filter doesn't trap the sends, see [`super::super::filter`].
//!
//! The supervisor treats an IPv4-mapped IPv6 address that the program gives on an IPv6 socket as
//! the IPv4 address. A filter matches an IPv4 address in either form: as an IPv4 filter, or as an
//! IPv6 filter of the mapped form, such as `[::ffff:c000:200]/120`, which is how the `LD_PRELOAD`
//! layer matches the address of an IPv6 socket. The `LD_PRELOAD` layer matches the address only in
//! the form that the program gives, so in that layer, an IPv4 filter doesn't match the connection
//! of an IPv6 socket, such as Java's, to an IPv4 address.
//!
//! Unlike the `LD_PRELOAD` layer, the supervisor sends the unconnected datagrams to every remote
//! address through the remote, not only the ones to port 53, because it executes the sends itself
//! anyway, see [`super::datagram`]. It also doesn't map a local connection to an address that the
//! remote DNS resolved back to its hostname, because the supervisor doesn't resolve the program's
//! hostnames yet.
//!
//! [`LayerSetup::ignores_outgoing_port`]: mirrord_layer_lib::setup::LayerSetup::ignores_outgoing_port
//! [`OutgoingSelector::goes_remote`]: mirrord_layer_lib::socket::OutgoingSelector::goes_remote

use std::{
    io,
    net::{IpAddr, SocketAddr},
};

use mirrord_intproxy_protocol::NetProtocol;
use mirrord_protocol::{
    DnsLookupError, ResolveErrorKindInternal, ResponseError,
    dns::{AddressFamily, GetAddrInfoRequestV2, GetAddrInfoResponse, SockType},
};
use nix::errno::Errno;

use super::{
    super::{Call, proxy::ProxyError},
    Net, Wait,
    outgoing::deadline_errno,
};
use crate::supervisor::CallResult;

/// What the program does with an address, which some rules of the module's docs depend on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Traffic {
    /// A `connect` of a socket of the protocol, or a send with `MSG_FASTOPEN`, which connects a
    /// stream.
    Connect(NetProtocol),

    /// A datagram whose send gives the address.
    SendTo,
}

impl Traffic {
    /// The protocol of the traffic, which decides whether `tcp` or `udp` applies to it.
    fn protocol(self) -> NetProtocol {
        match self {
            Self::Connect(protocol) => protocol,
            Self::SendTo => NetProtocol::Datagrams,
        }
    }
}

/// Where the traffic of a socket to an address goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Destination {
    /// The traffic goes to the address itself, through the kernel.
    Local,

    /// The traffic goes through the remote, to the local address that the intproxy gives for the
    /// address.
    Remote,
}

impl Net {
    /// Decides where the traffic to `addr` goes, see the module's docs, when that needs no
    /// hostname resolution. Returns [`None`] when it needs one, see [`Self::destination`].
    pub(super) fn destination_now(
        &self,
        addr: SocketAddr,
        traffic: Traffic,
    ) -> Option<Destination> {
        self.destination_with(addr, traffic, |_, _| Err(())).ok()
    }

    /// Decides where the traffic to `addr` goes, see the module's docs. A hostname resolution
    /// waits like `wait`, and fails with `expired` once the socket's timeout expires, see
    /// [`Wait::run`].
    pub(super) async fn destination(
        &self,
        call: &Call,
        addr: SocketAddr,
        traffic: Traffic,
        wait: Wait,
        expired: i32,
    ) -> CallResult<Destination> {
        // Each name that a filter asked for, and the IPs that the name resolved to. The supervisor
        // applies the rules again after each resolution, with the names resolved so far. So it
        // asks for the names in the same order as the `LD_PRELOAD` layer, which resolves each name
        // when a rule first needs it.
        let mut resolved: Vec<(String, Vec<IpAddr>)> = Vec::new();

        loop {
            let decided = self.destination_with(addr, traffic, |name, port| {
                match resolved.iter().find(|(resolved, _)| resolved == name) {
                    Some((_, ips)) => Ok(ips.contains(&addr.ip())),
                    None => Err((name.to_owned(), port)),
                }
            });
            let (name, port) = match decided {
                Ok(destination) => return Ok(destination),
                Err(unresolved) => unresolved,
            };

            let resolution = self.resolve(&name, port, addr, traffic.protocol());
            let ips = wait.run(call, expired, resolution).await??;
            tracing::debug!(name, ?ips, "resolved a hostname of the outgoing filter");
            resolved.push((name, ips));
        }
    }

    /// Applies the rules of the module's docs, with `name_matches` deciding whether a hostname of
    /// the filter matches `addr`, see [`OutgoingSelector::goes_remote`].
    ///
    /// [`OutgoingSelector::goes_remote`]: mirrord_layer_lib::socket::OutgoingSelector::goes_remote
    fn destination_with<E>(
        &self,
        addr: SocketAddr,
        traffic: Traffic,
        mut name_matches: impl FnMut(&str, u16) -> Result<bool, E>,
    ) -> Result<Destination, E> {
        let protocol = traffic.protocol();
        let outgoing = self.setup.outgoing_config();
        let enabled = match protocol {
            NetProtocol::Stream => outgoing.tcp,
            NetProtocol::Datagrams => outgoing.udp,
            _ => false,
        };
        let ip = addr.ip();
        // A datagram to port 53, which the `LD_PRELOAD` layer sends through the remote for the
        // program's DNS queries, see the module's docs.
        let dns_datagram = traffic == Traffic::SendTo && addr.port() == 53;
        let local = !dns_datagram
            && (!enabled
                || (outgoing.ignore_localhost && (ip.is_loopback() || ip.is_unspecified()))
                || self.setup.ignores_outgoing_port(&addr));
        if local {
            return Ok(Destination::Local);
        }

        let selector = self.setup.outgoing_selector();
        let mut remote = selector.goes_remote(addr, protocol, &mut name_matches)?;
        // The IPv4-mapped form of an IPv4 address, see the module's docs. For an IPv4 address, a
        // hostname of a filter resolves to IPv4 addresses, see `Self::resolve`, so only the
        // addresses and the subnets of the filter may match the mapped form.
        if let IpAddr::V4(v4) = ip {
            let mapped = SocketAddr::new(v4.to_ipv6_mapped().into(), addr.port());
            let mapped_remote = selector.goes_remote(mapped, protocol, |_, _| Ok(false))?;
            remote = if selector.is_local() {
                remote && mapped_remote
            } else {
                remote || mapped_remote
            };
        }
        Ok(if remote {
            Destination::Remote
        } else {
            Destination::Local
        })
    }

    /// Resolves a hostname of the outgoing filter, for a connection to `addr`, as the `LD_PRELOAD`
    /// layer does: with the remote DNS, when it's on and the filter is a `remote` one, and with the
    /// local resolver otherwise.
    ///
    /// A name without addresses resolves to none, and so does a name that the local resolver fails
    /// to resolve. A failed remote resolution fails the call like a failed outgoing request.
    async fn resolve(
        &self,
        name: &str,
        port: u16,
        addr: SocketAddr,
        protocol: NetProtocol,
    ) -> io::Result<Vec<IpAddr>> {
        if !self.setup.remote_dns_enabled() || self.setup.outgoing_selector().is_local() {
            return Ok(match tokio::net::lookup_host((name, 0)).await {
                Ok(resolved) => resolved.map(|resolved| resolved.ip()).collect(),
                Err(error) => {
                    tracing::debug!(name, %error, "a hostname of the outgoing filter didn't resolve");
                    Vec::new()
                }
            });
        }

        let request = GetAddrInfoRequestV2 {
            node: name.to_owned(),
            service_port: port,
            flags: 0,
            family: if addr.is_ipv4() {
                AddressFamily::Ipv4Only
            } else {
                AddressFamily::Ipv6Only
            },
            socktype: match protocol {
                NetProtocol::Stream => SockType::Stream,
                _ => SockType::Dgram,
            },
            protocol: 0,
        };

        match self.proxy.request_in_time(request).await {
            Ok(GetAddrInfoResponse(Ok(lookup))) => {
                Ok(lookup.into_iter().map(|record| record.ip).collect())
            }
            Ok(GetAddrInfoResponse(Err(ResponseError::DnsLookup(DnsLookupError {
                kind: ResolveErrorKindInternal::NoRecordsFound(..),
            })))) => Ok(Vec::new()),
            Ok(GetAddrInfoResponse(Err(error))) => {
                tracing::warn!(name, %error, "the remote failed to resolve a hostname of the outgoing filter");
                Err(io::Error::from(Errno::ECONNREFUSED))
            }
            Err(ProxyError::TimedOut) => {
                tracing::warn!(
                    name,
                    "the remote resolution of a hostname of the outgoing filter timed out"
                );
                Err(io::Error::from_raw_os_error(deadline_errno(protocol)))
            }
            Err(error) => {
                tracing::warn!(name, %error, "the remote resolution of a hostname of the outgoing filter failed");
                Err(io::Error::from(Errno::EIO))
            }
        }
    }
}
