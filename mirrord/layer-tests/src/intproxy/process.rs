//! The helpers of the tests of the seccomp layer's process handling: the remote hostname that an
//! app gets.

use super::{HOSTNAME, TestIntProxy};

impl TestIntProxy {
    /// The first line of the remote `/etc/hostname`, with its newline, which [`Self::try_recv`]
    /// serves to the seccomp layer, so an app under the seccomp layer gets it as its hostname.
    pub const REMOTE_HOSTNAME: &[u8] = HOSTNAME;
}
