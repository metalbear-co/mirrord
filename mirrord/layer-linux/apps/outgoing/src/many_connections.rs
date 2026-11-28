//! Connects to the remote from many threads at the same time, and closes the sockets, so that the
//! test can check that the supervisor closes the intproxy's connections once the sockets are gone.
//! The first argument is the number of threads, and the second the number of iterations of each
//! thread. In each iteration, a thread makes an HTTP request to 192.0.2.1:80 on a new connection,
//! a UDP echo with 192.0.2.1:9191 on a connected socket, and one on an unconnected socket. Then
//! the program prints `CLOSED`, and keeps running for 20 s, so that the test sees the closes while
//! the program runs.

use std::{net::TcpStream, os::fd::AsRawFd, thread, time::Duration};

use clap::Parser;
use layer_linux_apps_common::{
    net::{set_timeouts, tcp_socket},
    outgoing::{
        REMOTE_HTTP_PORT, REMOTE_UDP_PORT, connected_udp_socket, http_get, remote, udp_socket,
    },
    signals::with_signals_blocked,
};
use nix::sys::socket::{
    AddressFamily, MsgFlags, SockaddrStorage, connect, recv, recvfrom, send, sendto,
};

#[derive(Parser)]
struct Args {
    /// The number of threads that connect.
    threads: usize,

    /// The number of times that each thread connects.
    iterations: usize,
}

pub fn main() -> anyhow::Result<()> {
    /// How long the program keeps running after it has closed the sockets.
    const HOLD: Duration = Duration::from_secs(20);

    let Args {
        threads,
        iterations,
    } = Args::parse();
    thread::scope(|scope| {
        for worker in 0..threads {
            with_signals_blocked(|| {
                scope.spawn(move || {
                    for iteration in 0..iterations {
                        connect_once(worker, iteration)
                            .unwrap_or_else(|error| panic!("worker {worker}: {error:#}"));
                    }
                })
            });
        }
    });

    println!("CLOSED");
    thread::sleep(HOLD);

    Ok(())
}

/// Makes the HTTP request and the UDP echoes of one iteration of the thread `worker`.
fn connect_once(worker: usize, iteration: usize) -> anyhow::Result<()> {
    let mut buffer = [0; 256];

    let stream = TcpStream::from(tcp_socket(AddressFamily::Inet)?);
    set_timeouts(&stream);
    connect(stream.as_raw_fd(), &remote(REMOTE_HTTP_PORT))?;
    http_get(&stream, "/stress");

    let socket = connected_udp_socket()?;
    set_timeouts(&socket);
    let payload = format!("connected-{worker}-{iteration}");
    let echoed = send(socket.as_raw_fd(), payload.as_bytes(), MsgFlags::empty())
        .and_then(|_| recvfrom::<SockaddrStorage>(socket.as_raw_fd(), &mut buffer))
        .map(|(len, _)| buffer.get(..len).unwrap_or_default());
    assert_eq!(
        echoed,
        Ok(payload.as_bytes()),
        "worker {worker}: the connected socket should receive the echo"
    );

    let socket = udp_socket()?;
    set_timeouts(&socket);
    let payload = format!("unconnected-{worker}-{iteration}");
    let echoed = sendto(
        socket.as_raw_fd(),
        payload.as_bytes(),
        &remote(REMOTE_UDP_PORT),
        MsgFlags::empty(),
    )
    .and_then(|_| recv(socket.as_raw_fd(), &mut buffer, MsgFlags::empty()))
    .map(|len| buffer.get(..len).unwrap_or_default());
    assert_eq!(
        echoed,
        Ok(payload.as_bytes()),
        "worker {worker}: the unconnected socket should receive the echo"
    );

    Ok(())
}
