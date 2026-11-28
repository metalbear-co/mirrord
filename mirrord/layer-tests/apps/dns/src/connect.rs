//! Connects to a name that it resolves with `getaddrinfo(3)`, sends `ping`, and expects it back
//! from an echo server of the test: `connect <name> <port>`.

use std::{
    io::{Read, Write},
    net::{IpAddr, SocketAddr, TcpStream},
};

use clap::Parser;
use layer_linux_apps_common::{arm_watchdog, dns::AddrInfo, net::set_timeouts};
use nix::sys::socket::AddressFamily;

#[derive(Parser)]
struct Arguments {
    name: String,

    port: u16,
}

pub fn main() {
    arm_watchdog(crate::WATCHDOG_SECONDS);
    let Arguments { name, port } = Arguments::parse();

    let addresses = AddrInfo::lookup(&name, AddressFamily::Inet)
        .unwrap_or_else(|error| panic!("getaddrinfo({name}): {error}"));
    let Some(ip @ IpAddr::V4(..)) = addresses.addresses().next() else {
        panic!("getaddrinfo({name}) should give an IPv4 address");
    };
    let address = SocketAddr::new(ip, port);

    let mut stream =
        TcpStream::connect(address).unwrap_or_else(|error| panic!("connect({address}): {error}"));
    set_timeouts(&stream);
    stream.write_all(b"ping").expect("write ping");
    let mut echo = [0; 4];
    stream.read_exact(&mut echo).expect("read the echo of ping");
    assert_eq!(&echo, b"ping", "the server should echo ping");
}
