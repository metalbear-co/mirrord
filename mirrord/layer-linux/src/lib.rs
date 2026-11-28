//! The seccomp layer: the mirrord layer that intercepts the syscalls of the user's program with
//! seccomp, so that it works even with static binaries, like Go programs built without cgo.
//!
//! mirrord has two layers on Linux:
//!
//! - The `LD_PRELOAD` layer hooks libc's functions and, in a dynamically linked Go program, Go's
//!   own syscall functions. A static binary never reads `LD_PRELOAD`, so it never loads this
//!   layer.
//! - The seccomp layer runs the program under a seccomp filter, whose [user notifications] send
//!   the syscalls that mirrord handles to another process. That process completes them on the
//!   program's behalf, or tells the kernel to execute them.
//!
//! The seccomp layer runs as two processes, both roles of the mirrord CLI:
//!
//! - The [`wrapper`] is what the user runs in place of the program. It starts the supervisor,
//!   forwards signals to the program, and mirrors the program's stops and exit, so that the shell
//!   sees the wrapper as the program.
//! - The [`supervisor`] is the wrapper's child, and the parent of the program. It forks the
//!   program with the filter installed, handles the notifications, and reports the program's state
//!   to the wrapper over the [`status`] channel.
//!
//! In a container that `mirrord container` runs, the roles run from a binary of their own instead,
//! `mirrord-layer-linux`, which links musl statically, so that it needs no glibc in the image (see
//! `src/main.rs`).
//!
//! The supervisor must be an ancestor of the program, because the default `ptrace_scope=1` of
//! [Yama] (for example on Ubuntu) only allows an ancestor to read the program's memory and
//! descriptors (`process_vm_readv(2)`, `pidfd_getfd(2)`), and the supervisor needs both to handle a
//! syscall. A daemon that handles the notifications, while the CLI executes the program in its own
//! place, would be simpler, with no signals or exit status to pass on, but it wouldn't be the
//! program's ancestor.
//!
//! The supervisor executes the path syscalls on remote files with the intproxy, and gives the
//! program a dummy descriptor, an empty memfd, for each remote file that it opens. The filter traps
//! the data syscalls on every descriptor, and the supervisor emulates those on dummies with the
//! intproxy. This needs nothing from the machine, unlike FUSE. FUSE would keep the data in the
//! kernel's page cache, but it needs `/dev/fuse` and a setuid helper or `CAP_SYS_ADMIN`, and
//! cleanup of the mounts that a killed supervisor leaves behind. The cost is a trap per data
//! syscall, even on local descriptors, of about 4.5 µs.
//!
//! The supervisor sends the outgoing connections and datagrams that `feature.network.outgoing`
//! selects through the intproxy. It takes the program's socket with `pidfd_getfd(2)`, connects it
//! to the local address that the intproxy gives for the remote one, and fakes the remote addresses
//! in the syscalls that return them. It learns from `sock_diag`, or from `/proc/net` where netlink
//! isn't available, when a socket is destroyed, and then closes its connections in the intproxy.
//!
//! The supervisor subscribes, in the intproxy, to the ports that the program listens on and that
//! `feature.network.incoming` selects. The intproxy then connects to the program's listener for
//! each connection that the remote receives. The supervisor executes the accepts on such a
//! listener itself, to fake the remote addresses of the connections, and undoes the subscription
//! once `sock_diag` reports the listener destroyed.
//!
//! A static binary resolves names without the libc functions that the `LD_PRELOAD` layer hooks, so
//! the supervisor runs a DNS server, which resolves the names that `feature.network.dns` selects
//! with the remote, and forwards the other queries to the machine's nameservers. The program reads
//! a mocked `/etc/resolv.conf`, whose magic nameservers stand for the real ones. When the program
//! sends to a magic nameserver, the supervisor redirects the traffic to the DNS server. glibc's
//! `resolve` module of NSS asks systemd-resolved over varlink instead, so the supervisor connects
//! the program to a varlink endpoint of the DNS server in place of systemd-resolved's socket.
//!
//! With `feature.hostname`, the supervisor executes the program's `uname`, which glibc's and musl's
//! `gethostname` and Go's `os.Hostname` call, with the remote hostname as its `nodename`.
//!
//! The CLI runs the probe ([`Role::Probe`]) before it runs a program under the seccomp layer, so
//! that it tells the user what the machine lacks before the program's output reaches the terminal.
//!
//! The seccomp layer supports Linux 6.9 and newer, the first version with `PIDFD_THREAD` (see
//! [`pidfd_open(2)`]). The supervisor needs it to read a thread's descriptors without races. The
//! seccomp layer needs no privileges.
//!
//! The integration tests in `tests/` run the test apps in `apps/`: Rust programs, each built
//! against glibc and against musl, and Go programs.
//!
//! [user notifications]: https://man7.org/linux/man-pages/man2/seccomp_unotify.2.html
//! [Yama]: https://www.kernel.org/doc/html/latest/admin-guide/LSM/Yama.html
//! [`pidfd_open(2)`]: https://man7.org/linux/man-pages/man2/pidfd_open.2.html
#![cfg(target_os = "linux")]

use std::{ffi::OsString, os::fd::RawFd, path::PathBuf};

mod probe;
mod status;
mod supervisor;
mod sys;
mod wrapper;

pub use probe::{ProbeError, default_sigchld, probe};
pub use wrapper::hidden_loader_variable;
pub use wrapper::main as wrapper_main;

/// The roles of the seccomp layer, each a subcommand of the executable that runs it: of
/// `mirrord layer-linux` in the CLI, and of `mirrord-layer-linux` in a container.
#[derive(Debug, clap::Subcommand)]
pub enum Role {
    /// Runs the program under the seccomp layer, in place of the program itself.
    Wrapper {
        /// The path of the program's executable. Without it, the program's `argv[0]` is looked
        /// up in `PATH`.
        #[arg(long)]
        executable: Option<PathBuf>,

        /// The number of an inherited descriptor, the write end of a pipe, which tells whether the
        /// program is executed. The supervisor's child writes one byte to it right before it
        /// executes the program, and after a failed `execve`, the errno as a native-endian `i32`.
        /// The pipe closes once the program is executed, or once the wrapper, the supervisor and
        /// the supervisor's child have exited, without data when the layer fails before the
        /// `execve`. `mirrord ci start` passes it when it spawns the wrapper rather than the
        /// program, so that it fails when the program can't be executed, as when it spawns the
        /// program itself.
        #[arg(long)]
        exec_errno_fd: Option<RawFd>,

        /// The program's arguments, starting with its `argv[0]`.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        command: Vec<OsString>,
    },

    /// Runs the program under the seccomp filter and handles its trapped syscalls. Only the
    /// wrapper runs it, as its child.
    Supervisor {
        /// The program and its arguments.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        command: Vec<OsString>,
    },

    /// Checks that the machine lets the seccomp layer run a program, and prints what it lacks.
    Probe,
}

impl Role {
    /// Runs the role, and exits with the role's exit status.
    ///
    /// The roles fork, so this must run before anything starts a thread, like a Tokio runtime.
    ///
    /// * `prefix` - the arguments before the role's name with which this executable runs a role,
    ///   which the wrapper needs to run the supervisor.
    pub fn run(self, prefix: &[&str]) -> ! {
        match self {
            Self::Wrapper {
                executable,
                exec_errno_fd,
                command,
            } => wrapper::main(prefix, executable, exec_errno_fd, command),
            Self::Supervisor { command } => supervisor::main(command),
            Self::Probe => probe::main(),
        }
    }
}
