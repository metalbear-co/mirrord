//! Makes a UDP connect to the remote's echo server at 192.0.2.1:9191 in a thread, while the test
//! delays the answer to the intproxy's connect request, and meanwhile a connect of the same socket
//! to a local socket. The socket must end up connected to the local peer, as it would without the
//! layer, where the remote connect completes first and the local connect then replaces its peer.

use std::{net::Ipv4Addr, os::fd::AsRawFd, sync::mpsc, thread};

use anyhow::Context;
use layer_linux_apps_common::{
    net::{Address, expect_address, set_timeouts},
    outgoing::{REMOTE_UDP_PORT, expect_payload, remote, send_payload, udp_socket},
    signals::with_signals_blocked,
    task::{BLOCK_TIMEOUT, Task},
};
use nix::{
    sys::socket::{MsgFlags, SockaddrIn, bind, connect, getsockname, recv},
    unistd::gettid,
};

pub fn main() -> anyhow::Result<()> {
    let local = udp_socket()?;
    let local_address = bind(local.as_raw_fd(), &SockaddrIn::new(127, 0, 0, 1, 0))
        .and_then(|()| getsockname::<SockaddrIn>(local.as_raw_fd()))
        .context("the local socket")?;
    set_timeouts(&local);
    let socket = udp_socket()?;

    let (tid_tx, tid_rx) = mpsc::channel();
    let remote_connect = thread::scope(|scope| {
        let connector = with_signals_blocked(|| {
            scope.spawn(|| {
                let _ = tid_tx.send(gettid());
                connect(socket.as_raw_fd(), &remote(REMOTE_UDP_PORT))
            })
        });
        let tid = tid_rx.recv().expect("the connector sends its tid");
        let task = Task::open(tid)?;
        assert!(
            task.wait_until_sleeping_in(&[libc::SYS_connect]),
            "the remote connect should block within {BLOCK_TIMEOUT:?}"
        );
        connect(socket.as_raw_fd(), &local_address).context("the local connect")?;
        anyhow::Ok(connector.join().expect("the connector doesn't panic"))
    })?;
    remote_connect.context("the remote connect")?;

    expect_address(
        "getpeername",
        Address::peer(&socket),
        Ipv4Addr::LOCALHOST,
        Some(local_address.port()),
    );
    send_payload(&socket, "race");
    let mut buffer = [0; 64];
    let received = recv(local.as_raw_fd(), &mut buffer, MsgFlags::empty())
        .map(|len| buffer.get(..len).unwrap_or_default());
    expect_payload("the local peer", received, "race");

    Ok(())
}
