use std::{
    net::{IpAddr, Ipv6Addr, SocketAddr},
    num::ParseIntError,
    str::FromStr,
};

use mirrord_protocol::outgoing::SocketAddress;
use nom::{
    IResult,
    branch::alt,
    bytes::complete::{tag, take_until},
    character::complete::{alphanumeric1, digit1},
    combinator::{opt, verify},
    multi::many1,
    sequence::{delimited, preceded, terminated},
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tracing::Level;

/// The protocols we support in [`ProtocolAndAddressFilter`].
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProtocolFilter {
    #[default]
    Any,
    Tcp,
    Udp,
}

#[derive(Error, Debug)]
#[error("invalid protocol: {0}")]
pub struct ParseProtocolError(String);

impl FromStr for ProtocolFilter {
    type Err = ParseProtocolError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let lowercase = s.to_lowercase();

        match lowercase.as_str() {
            "any" => Ok(Self::Any),
            "tcp" => Ok(Self::Tcp),
            "udp" => Ok(Self::Udp),
            invalid => Err(ParseProtocolError(invalid.to_owned())),
        }
    }
}

/// <!--${internal}-->
/// Parsed addresses can be one of these 3 variants.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum AddressFilter {
    /// Only port was specified.
    Port(u16),

    /// Just a plain old [`SocketAddr`], specified as `a.b.c.d:e`.
    ///
    /// We treat `0`s here as if it meant **any**, so `0.0.0.0` means we filter any IP, and `:0`
    /// means any port.
    Socket(SocketAddr),

    /// A named address, as we cannot resolve it here, specified as `name:a`.
    ///
    /// We can only resolve such names on the mirrord layer `connect` call, as we have to check if
    /// the user enabled the DNS feature or not (and thus, resolve it through the remote pod, or
    /// the local app).
    Name(String, u16),

    /// Just a plain old subnet and a port, specified as `a.b.c.d/e:f`.
    Subnet(ipnet::IpNet, u16),
}

impl AddressFilter {
    pub fn port(&self) -> u16 {
        match self {
            Self::Port(port) => *port,
            Self::Name(_, port) => *port,
            Self::Socket(socket) => socket.port(),
            Self::Subnet(_, port) => *port,
        }
    }

    /// Checks if `self` applies to either `address` (for most cases of [`AddressFilter`]) or to
    /// `remote_hostname` (when the filter is [`AddressFilter::Name`]).
    ///
    /// There are 3 special cases that we have to check for an `AddressFilter`:
    ///
    /// 1. `port == 0`: we take this to mean that the filter should match on any `port` that gets
    ///    passed in `address`;
    /// 2. `self_ip.is_unspecified() == true`: similar to the port case, if the filter has an
    ///    unspecified ip, it matches on any ip in `address`;
    /// 3. `AddressFilter::Name`: the `remote_hostname` comes with the full name, like
    ///    `www.przepisy.pl` so we can just check if the filter is in it;
    #[tracing::instrument(level = Level::DEBUG, ret)]
    pub fn matches_socket_address(
        &self,
        address: &SocketAddress,
        remote_hostname: Option<&String>,
    ) -> bool {
        match self {
            AddressFilter::Port(port) => {
                *port == 0 || address.get_port().is_some_and(|p| *port == p)
            }
            AddressFilter::Socket(socket_addr) => {
                let self_ip = socket_addr.ip();
                let self_port = socket_addr.port();

                (self_ip.is_unspecified() || address.get_ip().is_some_and(|ip| self_ip == ip))
                    && (self_port == 0 || address.get_port().is_some_and(|p| self_port == p))
            }
            AddressFilter::Subnet(ip_net, port) if let Some(ip) = address.get_ip() => {
                ip_net.contains(&ip)
                    && (*port == 0 || address.get_port().is_some_and(|p| *port == p))
            }

            AddressFilter::Name(hostname, port) if let Some(remote_hostname) = remote_hostname => {
                (*port == 0 || address.get_port().is_some_and(|actual| *port == actual))
                    && remote_hostname.contains(hostname)
            }
            _ => false,
        }
    }
}

#[derive(Error, Debug)]
pub enum AddressFilterError {
    #[error("parsing with nom failed: {0}")]
    Nom(nom::Err<nom::error::Error<String>>),

    #[error("parsing port number failed: {0}")]
    ParsePort(ParseIntError),

    #[error("parsing left trailing value: {0}")]
    TrailingValue(String),

    #[error("parsing subnet prefix length failed: {0}")]
    ParseSubnetPrefixLength(ParseIntError),

    #[error("parsing subnet base IP address failed")]
    ParseSubnetBaseAddress,

    #[error("invalid subnet: {0}")]
    SubnetPrefixLen(#[from] ipnet::PrefixLenError),

    #[error("provided empty string")]
    Empty,
}

impl From<nom::Err<nom::error::Error<&str>>> for AddressFilterError {
    fn from(value: nom::Err<nom::error::Error<&str>>) -> Self {
        Self::Nom(value.to_owned())
    }
}

impl std::fmt::Display for AddressFilter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AddressFilter::Port(port) => {
                f.write_str(":")?;
                f.write_str(&port.to_string())?;
            }
            AddressFilter::Socket(socket_addr) => {
                write!(f, "{socket_addr}")?;
            }
            AddressFilter::Name(name, port) => {
                f.write_str(name)?;
                f.write_str(":")?;
                f.write_str(&port.to_string())?;
            }
            AddressFilter::Subnet(ip_net, port) => match ip_net.addr() {
                IpAddr::V4(addr) => write!(f, "{addr}/{}:{port}", ip_net.prefix_len())?,
                IpAddr::V6(addr) => write!(f, "[{addr}]/{}:{port}", ip_net.prefix_len())?,
            },
        }
        Ok(())
    }
}

impl FromStr for AddressFilter {
    type Err = AddressFilterError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        // Perform the basic parsing.
        let (rest, address) = address(input)?;
        let (rest, subnet) = subnet(rest)?;
        let (rest, port) = port(rest)?;

        if !rest.is_empty() {
            return Err(Self::Err::TrailingValue(rest.to_owned()));
        }

        match (address, subnet, port) {
            // Only port specified.
            (None, None, Some(port)) => {
                let port = port.parse::<u16>().map_err(AddressFilterError::ParsePort)?;

                Ok(Self::Port(port))
            }

            // Subnet specified. Address must be IP.
            (Some(address), Some(subnet), port) => {
                let as_ip = address
                    .parse::<IpAddr>()
                    .map_err(|_| AddressFilterError::ParseSubnetBaseAddress)?;
                let prefix_len = subnet
                    .parse::<u8>()
                    .map_err(AddressFilterError::ParseSubnetPrefixLength)?;
                let ip_net = ipnet::IpNet::new(as_ip, prefix_len)?;

                let port = port
                    .map(u16::from_str)
                    .transpose()
                    .map_err(AddressFilterError::ParsePort)?
                    .unwrap_or(0);

                Ok(Self::Subnet(ip_net, port))
            }

            // Subnet not specified. Address can be a name or an IP.
            (Some(address), None, _) => {
                let port = port
                    .map(u16::from_str)
                    .transpose()
                    .map_err(AddressFilterError::ParsePort)?
                    .unwrap_or(0);

                let result = address
                    .parse::<IpAddr>()
                    .map(|ip| Self::Socket(SocketAddr::new(ip, port)))
                    .unwrap_or(Self::Name(address, port));

                Ok(result)
            }

            // Subnet specified but address is missing, error.
            (None, Some(_), _) => Err(AddressFilterError::ParseSubnetBaseAddress),

            // Nothing is specified, error.
            (None, None, None) => Err(AddressFilterError::Empty),
        }
    }
}

/// <!--${internal}-->
/// The parsed filter with its [`ProtocolFilter`] and [`AddressFilter`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProtocolAndAddressFilter {
    /// Valid protocol types.
    pub protocol: ProtocolFilter,

    /// Address|name|subnet we're going to filter.
    pub address: AddressFilter,
}

#[derive(Error, Debug)]
pub enum ProtocolAndAddressFilterError {
    #[error(transparent)]
    Address(#[from] AddressFilterError),
    #[error(transparent)]
    Protocol(#[from] ParseProtocolError),
}

impl From<nom::Err<nom::error::Error<&str>>> for ProtocolAndAddressFilterError {
    fn from(value: nom::Err<nom::error::Error<&str>>) -> Self {
        Self::Address(value.into())
    }
}

impl FromStr for ProtocolAndAddressFilter {
    type Err = ProtocolAndAddressFilterError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        // Perform the basic parsing.
        let (rest, protocol) = protocol(input)?;
        let protocol = protocol.parse()?;

        let address = rest.parse().or_else(|error| match error {
            AddressFilterError::Empty => Ok(AddressFilter::Port(0)),
            other => Err(other),
        })?;

        Ok(Self { protocol, address })
    }
}

/// <!--${internal}-->
///
/// Parses `tcp://`, extracting the `tcp` part, and discarding the `://`.
fn protocol(input: &str) -> IResult<&str, &str> {
    let (rest, protocol) = opt(terminated(take_until("://"), tag("://")))(input)?;
    let protocol = protocol.unwrap_or("any");

    Ok((rest, protocol))
}

/// <!--${internal}-->
///
/// We try to parse 3 different kinds of values here:
///
/// 1. `name.with.dots`;
/// 2. `1.2.3.4.5.6`;
/// 3. `[dad:1337:fa57::0]`
///
/// Where 1 and 2 are handled by `dotted_address`.
///
/// The parser is not interested in only eating correct values here for hostnames, ip addresses,
/// etc., it just tries to get a good enough string that could be parsed by
/// `SocketAddr::parse`, or `IpNet::parse`.
fn address(input: &str) -> IResult<&str, Option<String>> {
    let ipv6 = many1(alt((alphanumeric1, tag(":"))));
    let ipv6_host = delimited(tag("["), ipv6, tag("]"));
    // IPv4-mapped addresses are printed with dots, as in `::ffff:127.0.0.1`. Unlike the text of
    // `ipv6_host`, text with dots has to be a valid IPv6 address.
    let dotted_ipv6 = many1(alt((alphanumeric1, tag(":"), tag("."))));
    let dotted_ipv6_host = verify(
        delimited(tag("["), dotted_ipv6, tag("]")),
        |address: &Vec<&str>| address.concat().parse::<Ipv6Addr>().is_ok(),
    );

    let host_char = alt((alphanumeric1, tag("-"), tag("_"), tag(".")));
    let dotted_address = many1(host_char);

    let (rest, address) = opt(alt((dotted_address, ipv6_host, dotted_ipv6_host)))(input)?;

    let address = address.map(|addr| addr.concat());

    Ok((rest, address))
}

/// <!--${internal}-->
///
/// Parses `/24`, extracting the `24` part, and discarding the `/`.
fn subnet(input: &str) -> IResult<&str, Option<&str>> {
    let subnet_parser = preceded(tag("/"), digit1);
    let (rest, subnet) = opt(subnet_parser)(input)?;

    Ok((rest, subnet))
}

/// <!--${internal}-->
///
/// Parses `:1337`, extracting the `1337` part, and discarding the `:`.
///
/// Returns [`None`] if it doesn't parse anything.
fn port(input: &str) -> IResult<&str, Option<&str>> {
    let port_parser = preceded(tag(":"), digit1);
    let (rest, port) = opt(port_parser)(input)?;

    Ok((rest, port))
}

#[cfg(test)]
mod tests {
    use ipnet::IpNet;
    use rstest::{fixture, rstest};

    use super::*;

    // Valid configs.
    #[fixture]
    fn full() -> &'static str {
        "tcp://1.2.3.0/24:7777"
    }

    #[fixture]
    fn full_converted() -> ProtocolAndAddressFilter {
        ProtocolAndAddressFilter {
            protocol: ProtocolFilter::Tcp,
            address: AddressFilter::Subnet(IpNet::from_str("1.2.3.0/24").unwrap(), 7777),
        }
    }

    #[fixture]
    fn ipv6() -> &'static str {
        "tcp://[2800:3f0:4001:81e::2004]:7777"
    }

    #[fixture]
    fn ipv6_converted() -> ProtocolAndAddressFilter {
        ProtocolAndAddressFilter {
            protocol: ProtocolFilter::Tcp,
            address: AddressFilter::Socket(
                SocketAddr::from_str("[2800:3f0:4001:81e::2004]:7777").unwrap(),
            ),
        }
    }

    #[fixture]
    fn protocol_only() -> &'static str {
        "tcp://"
    }

    #[fixture]
    fn protocol_only_converted() -> ProtocolAndAddressFilter {
        ProtocolAndAddressFilter {
            protocol: ProtocolFilter::Tcp,
            address: AddressFilter::Port(0),
        }
    }

    #[fixture]
    fn name() -> &'static str {
        "tcp://google.com:7777"
    }

    #[fixture]
    fn name_converted() -> ProtocolAndAddressFilter {
        ProtocolAndAddressFilter {
            protocol: ProtocolFilter::Tcp,
            address: AddressFilter::Name("google.com".to_owned(), 7777),
        }
    }

    #[fixture]
    fn name_only() -> &'static str {
        "rust-lang.org"
    }

    #[fixture]
    fn name_only_converted() -> ProtocolAndAddressFilter {
        ProtocolAndAddressFilter {
            protocol: ProtocolFilter::Any,
            address: AddressFilter::Name("rust-lang.org".to_owned(), 0),
        }
    }

    #[fixture]
    fn localhost() -> &'static str {
        "localhost"
    }

    #[fixture]
    fn localhost_converted() -> ProtocolAndAddressFilter {
        ProtocolAndAddressFilter {
            protocol: ProtocolFilter::Any,
            address: AddressFilter::Name("localhost".to_owned(), 0),
        }
    }

    #[fixture]
    fn subnet_port() -> &'static str {
        "1.2.3.0/24:7777"
    }

    #[fixture]
    fn subnet_port_converted() -> ProtocolAndAddressFilter {
        ProtocolAndAddressFilter {
            protocol: ProtocolFilter::Any,
            address: AddressFilter::Subnet(IpNet::from_str("1.2.3.0/24").unwrap(), 7777),
        }
    }

    #[fixture]
    fn subnet_only() -> &'static str {
        "1.2.3.0/24"
    }

    #[fixture]
    fn subnet_only_converted() -> ProtocolAndAddressFilter {
        ProtocolAndAddressFilter {
            protocol: ProtocolFilter::Any,
            address: AddressFilter::Subnet(IpNet::from_str("1.2.3.0/24").unwrap(), 0),
        }
    }

    #[fixture]
    fn protocol_port() -> &'static str {
        "udp://:7777"
    }

    #[fixture]
    fn protocol_port_converted() -> ProtocolAndAddressFilter {
        ProtocolAndAddressFilter {
            protocol: ProtocolFilter::Udp,
            address: AddressFilter::Port(7777),
        }
    }

    #[fixture]
    fn port_only() -> &'static str {
        ":7777"
    }

    #[fixture]
    fn port_only_converted() -> ProtocolAndAddressFilter {
        ProtocolAndAddressFilter {
            protocol: ProtocolFilter::Any,
            address: AddressFilter::Port(7777),
        }
    }

    // Bad configs.
    #[fixture]
    fn name_with_subnet() -> &'static str {
        "tcp://google.com/24:7777"
    }

    #[fixture]
    fn port_protocol() -> &'static str {
        ":7777udp://"
    }

    #[fixture]
    fn fake_protocol() -> &'static str {
        "meow://"
    }

    #[rstest]
    #[case(full(), full_converted())]
    #[case(ipv6(), ipv6_converted())]
    #[case(protocol_only(), protocol_only_converted())]
    #[case(name(), name_converted())]
    #[case(name_only(), name_only_converted())]
    #[case(localhost(), localhost_converted())]
    #[case(subnet_port(), subnet_port_converted())]
    #[case(subnet_only(), subnet_only_converted())]
    #[case(protocol_port(), protocol_port_converted())]
    #[case(port_only(), port_only_converted())]
    fn valid_filters(#[case] input: &'static str, #[case] converted: ProtocolAndAddressFilter) {
        assert_eq!(
            ProtocolAndAddressFilter::from_str(input).unwrap(),
            converted
        );
    }

    #[rstest]
    #[case(name_with_subnet())]
    #[case(port_protocol())]
    #[case(fake_protocol())]
    #[should_panic]
    fn invalid_filters(#[case] input: &'static str) {
        ProtocolAndAddressFilter::from_str(input).unwrap();
    }

    #[rstest]
    #[case("api.example.com", 80, true)]
    #[case("api.example.com:443", 443, true)]
    #[case("api.example.com:443", 80, false)]
    fn hostname_filter_matches_port(
        #[case] filter: &str,
        #[case] remote_port: u16,
        #[case] expected: bool,
    ) {
        let filter = AddressFilter::from_str(filter).unwrap();
        let address = SocketAddress::Ip(SocketAddr::from(([192, 0, 2, 1], remote_port)));
        let hostname = "api.example.com".to_owned();

        assert_eq!(
            filter.matches_socket_address(&address, Some(&hostname)),
            expected
        );
    }

    #[rstest]
    #[case("[127.0.0.1]:80")]
    #[case("[::ffff:999.0.0.1]:80")]
    #[case("[example.com]:80")]
    fn dots_in_brackets_need_a_valid_ipv6_address(#[case] input: &str) {
        AddressFilter::from_str(input).unwrap_err();
    }

    #[rstest]
    #[case("127.0.0.1:80")]
    #[case("10.0.0.0/8:80")]
    #[case("[::1]:80")]
    #[case("[2001:db8::1]:0")]
    #[case("[::ffff:127.0.0.1]:80")]
    #[case("[fe80::]/64:80")]
    #[case("[::ffff:10.0.0.0]/104:80")]
    #[case("example.com:80")]
    #[case(":80")]
    fn address_filter_display_parses_back(#[case] input: &str) {
        let filter = AddressFilter::from_str(input).unwrap();
        let displayed = filter.to_string();

        assert_eq!(displayed, input);
        assert_eq!(AddressFilter::from_str(&displayed).unwrap(), filter);
    }
}
