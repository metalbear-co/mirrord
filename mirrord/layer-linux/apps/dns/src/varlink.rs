//! Calls `ResolveHostname` for a name on the varlink socket of
//! [systemd-resolved](https://www.freedesktop.org/software/systemd/man/latest/systemd-resolved.service.html),
//! as glibc's `resolve` module of NSS does, and prints the reply as `REPLY <json>`, or
//! `DISCONNECTED` when the connection closes without a reply: `varlink <name>`.

use std::{
    io::{BufRead, BufReader, ErrorKind, Read, Write},
    os::{
        fd::{AsFd, AsRawFd},
        unix::net::UnixStream,
    },
};

use anyhow::{Context, bail};
use clap::Parser;
use layer_linux_apps_common::{arm_watchdog, net::IO_TIMEOUT};
use nix::{
    errno::Errno,
    poll::{PollFd, PollFlags, PollTimeout, poll},
    sys::socket::{AddressFamily, SockFlag, SockType, UnixAddr, connect, socket},
};

/// The program's arguments.
#[derive(Parser)]
struct Arguments {
    /// The name that the program asks systemd-resolved for.
    name: String,
}

pub fn main() -> anyhow::Result<()> {
    const SOCKET: &str = "/run/systemd/resolve/io.systemd.Resolve";

    /// The maximum length of a reply, in bytes.
    const MAX_REPLY: u64 = 65535;

    arm_watchdog(crate::WATCHDOG_SECONDS);
    let Arguments { name } = Arguments::parse();

    // The program connects a non-blocking socket, and waits for the connect with `poll`, as glibc's
    // `resolve` module does, rather than with `UnixStream::connect`.
    let socket = socket(
        AddressFamily::Unix,
        SockType::Stream,
        SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK,
        None,
    )
    .context("socket")?;
    let address = UnixAddr::new(SOCKET).expect("the path fits in a `sockaddr_un`");
    match connect(socket.as_raw_fd(), &address) {
        Ok(()) => {}
        Err(Errno::EAGAIN | Errno::EINPROGRESS) => {
            let timeout = PollTimeout::try_from(IO_TIMEOUT).expect("the timeout is 5 s");
            let polled = poll(
                &mut [PollFd::new(socket.as_fd(), PollFlags::POLLOUT)],
                timeout,
            );
            assert_eq!(
                polled,
                Ok(1),
                "connect({SOCKET}): poll should report the connection"
            );
        }
        Err(error) => Err(error).with_context(|| format!("connect({SOCKET})"))?,
    }

    let mut stream = UnixStream::from(socket);
    stream.set_nonblocking(false).context("fcntl(O_NONBLOCK)")?;
    stream
        .set_read_timeout(Some(IO_TIMEOUT))
        .context("setsockopt(SO_RCVTIMEO)")?;

    let call = serde_json::json!({
        "method": "io.systemd.Resolve.ResolveHostname",
        "parameters": {
            "name": name,
            "family": libc::AF_INET,
            "flags": 0,
            "ifindex": 0,
        },
    });
    let mut message = serde_json::to_vec(&call).context("encode the call")?;
    // The NUL byte ends the message.
    message.push(0);
    stream.write_all(&message).context("write")?;

    let mut reply = Vec::new();
    let read = BufReader::new(&stream)
        .take(MAX_REPLY + 1)
        .read_until(0, &mut reply);
    match read {
        Ok(0) => println!("DISCONNECTED"),
        Err(error) if error.kind() == ErrorKind::ConnectionReset && reply.is_empty() => {
            println!("DISCONNECTED")
        }
        Err(error) => Err(error).context("read")?,
        Ok(_) => {
            let Some((0, message)) = reply.split_last() else {
                bail!(
                    "the connection closed in the middle of a reply, or the reply is longer than \
                     {MAX_REPLY} bytes"
                );
            };
            println!("REPLY {}", String::from_utf8_lossy(message));
        }
    }

    Ok(())
}
