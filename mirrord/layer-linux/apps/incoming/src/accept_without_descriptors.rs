//! Accepts without a free descriptor on a listener whose accepts the supervisor emulates, which
//! must fail with `EMFILE` right away, as it fails without the layer, and leave the connection
//! pending.
//!
//! `accept-without-descriptors <port>` adds a non-blocking TCP listener on 0.0.0.0:`<port>` to an
//! epoll. While an `RLIMIT_NOFILE` leaves no free descriptor, an accept must fail with `EMFILE`
//! right away, even before a connection has come. The program checks this with a non-blocking
//! accept, and with a blocking one with `SO_RCVTIMEO`. Then the accept of the program's connection
//! to the listener must fail with `EMFILE` under that limit too. Then epoll must report the
//! listener again within 1 s, as without the layer, and the accept must return the connection.

use core::assert_matches;
use std::{
    io,
    mem::DropGuard,
    net::Ipv4Addr,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use clap::Parser;
use layer_linux_apps_common::{
    arm_watchdog,
    incoming::{
        BACKLOG, READY_TIMEOUT, RECEIVE_TIMEOUT, accept_token, connect_with_token, tcp_listener,
    },
    net::{set_nonblocking, set_receive_timeout},
};
use nix::{
    errno::Errno,
    sys::{
        epoll::{Epoll, EpollCreateFlags, EpollEvent, EpollFlags},
        resource::{Resource, getrlimit, rlim_t, setrlimit},
        socket::{SockFlag, accept4},
    },
    unistd::dup,
};

use crate::WATCHDOG_SECONDS;

#[derive(Parser)]
struct Args {
    port: u16,
}

/// The soft and the hard `RLIMIT_NOFILE`.
type NofileLimits = (rlim_t, rlim_t);

/// Lowers the soft `RLIMIT_NOFILE` to the lowest free descriptor, so that no descriptor is free,
/// and returns a guard that holds the previous limits and restores them when it's dropped.
fn no_free_descriptor() -> anyhow::Result<DropGuard<NofileLimits, impl FnOnce(NofileLimits)>> {
    let (soft, hard) = getrlimit(Resource::RLIMIT_NOFILE).context("getrlimit")?;
    // `dup` returns the lowest free descriptor, and the returned `OwnedFd` closes it right away.
    let lowest_free = dup(io::stdin()).context("dup")?.as_raw_fd();
    setrlimit(Resource::RLIMIT_NOFILE, lowest_free as rlim_t, hard).context("setrlimit")?;

    Ok(DropGuard::new((soft, hard), |(soft, hard)| {
        setrlimit(Resource::RLIMIT_NOFILE, soft, hard).expect("restore the limit");
    }))
}

pub fn main() -> anyhow::Result<()> {
    /// How long epoll may take to report the listener again after the failed accept.
    const REPORTED_AGAIN_TIMEOUT: Duration = Duration::from_secs(1);

    arm_watchdog(WATCHDOG_SECONDS);
    let Args { port } = Args::parse();

    let listener = tcp_listener(port, BACKLOG)?;
    set_nonblocking(&listener, true).context("fcntl(O_NONBLOCK)")?;
    let epoll = Epoll::new(EpollCreateFlags::EPOLL_CLOEXEC)
        .and_then(|epoll| {
            let event = EpollEvent::new(EpollFlags::EPOLLIN, listener.as_raw_fd() as u64);
            epoll.add(&listener, event).map(|()| epoll)
        })
        .context("epoll")?;
    let accept_listener = || {
        accept4(listener.as_raw_fd(), SockFlag::SOCK_CLOEXEC)
            // SAFETY: `accept4` returned a new descriptor.
            .map(|connection| unsafe { OwnedFd::from_raw_fd(connection) })
    };

    // Before a connection has come, an accept without a free descriptor must fail with `EMFILE`
    // right away, as without the layer: a non-blocking one rather than with `EAGAIN`, and a
    // blocking one rather than once `SO_RCVTIMEO` expires. Then the listener is non-blocking
    // again, without `SO_RCVTIMEO`.
    let (nonblocking, blocking, blocked_for) = {
        let _limit = no_free_descriptor()?;
        let nonblocking = accept_listener();
        set_nonblocking(&listener, false).context("fcntl(O_NONBLOCK)")?;
        set_receive_timeout(&listener, RECEIVE_TIMEOUT).context("setsockopt(SO_RCVTIMEO)")?;
        let start = Instant::now();
        let blocking = accept_listener();
        (nonblocking, blocking, start.elapsed())
    };
    set_receive_timeout(&listener, Duration::ZERO).context("setsockopt(SO_RCVTIMEO)")?;
    set_nonblocking(&listener, true).context("fcntl(O_NONBLOCK)")?;
    assert_matches!(
        nonblocking,
        Err(Errno::EMFILE),
        "the non-blocking accept without a free descriptor should fail with EMFILE"
    );
    assert_matches!(
        blocking,
        Err(Errno::EMFILE),
        "the blocking accept without a free descriptor should fail with EMFILE"
    );
    assert!(
        blocked_for < RECEIVE_TIMEOUT / 2,
        "the blocking accept without a free descriptor should fail right away, and took \
         {blocked_for:?}"
    );

    let _client = connect_with_token((Ipv4Addr::LOCALHOST, port), "emfile-token")
        .with_context(|| format!("connect to 127.0.0.1:{port}"))?;
    let mut events = [EpollEvent::empty()];
    let ready_timeout = READY_TIMEOUT.as_millis() as u16;
    if epoll.wait(&mut events, ready_timeout) != Ok(1) {
        bail!("epoll didn't report the connection");
    }
    let accepted = {
        let _limit = no_free_descriptor()?;
        accept_listener()
    };
    assert_matches!(
        accepted,
        Err(Errno::EMFILE),
        "the accept without a free descriptor should fail with EMFILE"
    );

    // As without the layer, the connection is still pending, and epoll reports it.
    if epoll.wait(&mut events, REPORTED_AGAIN_TIMEOUT.as_millis() as u16) != Ok(1) {
        bail!(
            "epoll didn't report the listener again within {REPORTED_AGAIN_TIMEOUT:?} after the \
             failed accept"
        );
    }
    let accepted = accept_token(&listener).context("the accept after the failed one")?;
    assert_eq!(
        accepted.token, "emfile-token",
        "the accept after the failed one should return the client's token"
    );

    Ok(())
}
