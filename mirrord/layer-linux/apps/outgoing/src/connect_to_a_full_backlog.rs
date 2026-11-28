//! Makes a blocking TCP connect to 192.0.2.1:80 in a thread, with an `SO_SNDTIMEO` of 2 s, to a
//! remote whose local TCP server never completes a connection, because its backlog is full, so
//! the connect must fail with `EINPROGRESS` once the timeout expires, as without the layer.
//! Meanwhile, a `getsockname`, which the supervisor also answers, must return within 500 ms.

use std::{
    os::fd::AsRawFd,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use anyhow::Context;
use layer_linux_apps_common::{
    net::{Address, set_send_timeout, tcp_socket},
    outgoing::{REMOTE_HTTP_PORT, remote, udp_socket},
    signals::with_signals_blocked,
};
use nix::{
    errno::Errno,
    sys::socket::{AddressFamily, connect},
};

pub fn main() -> anyhow::Result<()> {
    /// The `SO_SNDTIMEO` of the connect.
    const SEND_TIMEOUT: Duration = Duration::from_secs(2);

    /// How long after the start of the connect the program checks that the supervisor still
    /// answers other syscalls.
    const PROBE_AFTER: Duration = Duration::from_millis(500);

    /// How long the probe may take.
    const PROBE_TIMEOUT: Duration = Duration::from_millis(500);

    let connected = AtomicBool::new(false);

    thread::scope(|scope| {
        let connector = with_signals_blocked(|| {
            scope.spawn(|| -> anyhow::Result<(nix::Result<()>, Duration)> {
                let stream = tcp_socket(AddressFamily::Inet)?;
                set_send_timeout(&stream, SEND_TIMEOUT).context("setsockopt(SO_SNDTIMEO)")?;
                let start = Instant::now();
                let result = connect(stream.as_raw_fd(), &remote(REMOTE_HTTP_PORT));
                let elapsed = start.elapsed();
                connected.store(true, Ordering::SeqCst);
                Ok((result, elapsed))
            })
        });
        thread::sleep(PROBE_AFTER);

        // The probe makes a syscall that the supervisor answers while the other thread's connect
        // waits.
        let probe = udp_socket()?;
        let start = Instant::now();
        Address::local(&probe).context("getsockname")?;
        let took = start.elapsed();
        assert!(
            !connected.load(Ordering::SeqCst),
            "the connect should not return before the probe"
        );
        assert!(
            took <= PROBE_TIMEOUT,
            "a getsockname should not wait for another thread's connect, and took {took:?}"
        );

        let (result, elapsed) = connector.join().expect("the connector doesn't panic")?;
        assert_eq!(
            result,
            Err(Errno::EINPROGRESS),
            "the connect should fail once SO_SNDTIMEO has expired, and returned after {elapsed:?}"
        );
        Ok(())
    })
}
