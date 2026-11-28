//! Checks the opens that remote files don't support: `O_TMPFILE` and `O_PATH` fail with
//! `EOPNOTSUPP`, and the opens of the remote FIFO `/remote/fifo` and the remote socket
//! `/remote/socket` with `ENXIO`, which the test serves as such.

use core::assert_matches;

use nix::{
    errno::Errno,
    fcntl::{OFlag, open},
    sys::stat::Mode,
};

pub fn main() {
    let opened = open(
        "/remote/data",
        OFlag::O_TMPFILE | OFlag::O_RDWR | OFlag::O_CLOEXEC,
        Mode::from_bits_truncate(0o600),
    );
    assert_matches!(
        opened,
        Err(Errno::EOPNOTSUPP),
        "open(/remote/data, O_TMPFILE) should fail with EOPNOTSUPP"
    );

    let opened = open(
        "/remote/hello.txt",
        OFlag::O_PATH | OFlag::O_CLOEXEC,
        Mode::empty(),
    );
    assert_matches!(
        opened,
        Err(Errno::EOPNOTSUPP),
        "open(/remote/hello.txt, O_PATH) should fail with EOPNOTSUPP"
    );

    // `O_NONBLOCK` keeps the open from waiting for a writer if it reaches the FIFO.
    let opened = open(
        "/remote/fifo",
        OFlag::O_RDONLY | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
        Mode::empty(),
    );
    assert_matches!(
        opened,
        Err(Errno::ENXIO),
        "an open of a remote FIFO should fail with ENXIO"
    );

    let opened = open(
        "/remote/socket",
        OFlag::O_RDONLY | OFlag::O_CLOEXEC,
        Mode::empty(),
    );
    assert_matches!(
        opened,
        Err(Errno::ENXIO),
        "an open of a remote socket should fail with ENXIO"
    );
}
