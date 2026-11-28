//! Makes two HTTP requests to the remote's server at 192.0.2.1:80 on one TCP connection, whose
//! `getpeername` must give the remote's address and whose `getsockname` must give the pod's,
//! 10.0.0.42, which the agent gave for the connection. When the buffer is too small for the
//! address, both must still report its full length, as they do without a layer.

use std::{
    mem,
    net::{Ipv4Addr, TcpStream},
    os::fd::AsRawFd,
};

use anyhow::Context;
use layer_linux_apps_common::{
    net::{Address, expect_address, set_timeouts, tcp_socket},
    outgoing::{REMOTE_HTTP_PORT, REMOTE_IP, http_get, remote},
};
use nix::{
    errno::Errno,
    sys::socket::{AddressFamily, connect},
};

pub fn main() -> anyhow::Result<()> {
    /// The pod's address, which the test gives the connections that it accepts.
    const POD_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 42);

    let stream = TcpStream::from(tcp_socket(AddressFamily::Inet)?);
    set_timeouts(&stream);
    connect(stream.as_raw_fd(), &remote(REMOTE_HTTP_PORT))
        .with_context(|| format!("connect({REMOTE_IP}:{REMOTE_HTTP_PORT})"))?;

    expect_address(
        "getpeername",
        Address::peer(&stream),
        REMOTE_IP,
        Some(REMOTE_HTTP_PORT),
    );
    expect_address("getsockname", Address::local(&stream), POD_IP, None);

    // nix's `getpeername` and `getsockname` always pass a buffer that holds any address.
    let calls: [(&str, unsafe extern "C" fn(_, _, _) -> _); 2] = [
        ("getpeername", libc::getpeername),
        ("getsockname", libc::getsockname),
    ];
    for (name, call) in calls {
        let mut small = [0u8; 4];
        let mut len = small.len() as libc::socklen_t;
        // SAFETY: the buffer holds `len` bytes.
        Errno::result(unsafe { call(stream.as_raw_fd(), small.as_mut_ptr().cast(), &mut len) })
            .with_context(|| format!("{name} into 4 bytes"))?;
        assert_eq!(
            len as usize,
            mem::size_of::<libc::sockaddr_in>(),
            "{name} into 4 bytes should report the full length"
        );
    }

    http_get(&stream, "/hello");
    http_get(&stream, "/again");

    Ok(())
}
