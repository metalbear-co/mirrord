//! Sends an A query for a name on an unconnected UDP socket to a nameserver, the way a program
//! that doesn't read `resolv.conf` does, and prints each address in the response as
//! `ANSWER <ip>`: `query <ip> <port> <name>`.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};

use anyhow::Context;
use clap::Parser;
use hickory_proto::{
    op::{Message, MessageType, Query},
    rr::{Name, RData, RecordType},
};
use layer_linux_apps_common::{arm_watchdog, net::set_timeouts};
use nix::sys::socket::{AddressFamily, SockFlag, SockType, socket};

/// The program's arguments.
#[derive(Parser)]
struct Arguments {
    /// The address of the nameserver.
    ip: Ipv4Addr,

    /// The port of the nameserver.
    port: u16,

    /// The name whose A records the query asks for.
    name: String,
}

/// Queries the nameserver for the A records of the name, and prints their addresses.
pub fn main() -> anyhow::Result<()> {
    arm_watchdog(crate::WATCHDOG_SECONDS);
    let Arguments { ip, port, name } = Arguments::parse();
    let server = SocketAddrV4::new(ip, port);

    let mut query = Message::query();
    query.metadata.recursion_desired = true;
    query.add_query(Query::query(
        Name::from_ascii(&name).with_context(|| format!("the name {name}"))?,
        RecordType::A,
    ));

    // The socket stays unbound until the `sendto`, like the socket of a program that sends its
    // first datagram right away. `UdpSocket::bind` would bind it before.
    let socket = UdpSocket::from(
        socket(
            AddressFamily::Inet,
            SockType::Datagram,
            SockFlag::SOCK_CLOEXEC,
            None,
        )
        .context("socket")?,
    );
    set_timeouts(&socket);
    let raw_query = query.to_vec().context("encode the query")?;
    let sent = socket
        .send_to(&raw_query, server)
        .with_context(|| format!("sendto({server})"))?;
    assert_eq!(
        sent,
        raw_query.len(),
        "sendto({server}) should send the whole query"
    );

    let mut buffer = [0; 1500];
    let (received, from) = socket.recv_from(&mut buffer).context("recvfrom")?;
    assert_eq!(
        from,
        SocketAddr::V4(server),
        "the response should come from the nameserver"
    );
    let response = Message::from_vec(&buffer[..received]).context("decode the response")?;
    assert_eq!(
        response.metadata.id, query.metadata.id,
        "the response should have the query's ID"
    );
    assert_eq!(
        response.metadata.message_type,
        MessageType::Response,
        "the nameserver's message should be a response"
    );

    for record in &response.answers {
        if let RData::A(address) = &record.data {
            println!("ANSWER {}", address.0);
        }
    }

    Ok(())
}
