//! The wrapper role: what the user runs in place of the program.
//!
//! The wrapper executes the supervisor as its child, with the same executable, and exits with the
//! supervisor's exit code, which is the program's.
//!
//! # Signals
//!
//! A signal that a process queued with `sigqueue(3)` reaches the program with its value and its
//! sender, as if the sender had queued it to the program itself. Every other signal that the
//! wrapper forwards reaches the program with `SI_USER` as its code, and the wrapper as its sender.
//!
//! The wrapper queues the signals that it receives before [`Status::Started`], including the ones
//! that the terminal generated: the program may not have existed, or joined the process group,
//! when the terminal sent them. When [`Status::Started`] comes, the wrapper forwards the queued
//! signals and the pending ones, and only then answers the supervisor with [`Answer::Forwarded`].
//! The supervisor starts the program only once it has the answer. Among the pending signals may
//! be one that the terminal sent after the program joined the process group, which the program
//! then received directly too: the wrapper can't tell when the terminal sent it.
//! The program can't tell that it got the signal twice either: both copies come before the
//! supervisor's child executes the program, while the child's dispositions can only be the default
//! actions and `SIG_IGN`, for which a signal that comes twice acts like one that comes once.
//!
//! A signal that a process other than the terminal sends to the whole job, like `kill %1` from a
//! shell, `timeout(1)`, or `kill(0, ...)` from a process of the job, reaches the program twice:
//! directly, as a member of the job, and from the wrapper, which forwards its own copy. A program
//! that handles the signal sees both, unless the second one comes while the first is still
//! pending. The wrapper can't tell such a signal from one sent to the wrapper alone, whose
//! `siginfo_t` is the same, and it must forward the latter, because an IDE or a container runtime
//! sends its stop signal to the wrapper alone. The program can't leave the job to get one copy
//! either. In a process group of its own, the program's parent, the supervisor, would be in
//! another session, so the kernel would consider the group orphaned and discard the terminal's
//! stop signals, see `supervisor::jobs`. And the wrapper would then have to forward a signal
//! either to the program alone or to the program's whole process group. Without the seccomp
//! layer, `kill %1` reaches the program's children in the job too, and `docker stop` reaches the
//! program alone, so either choice would get one of them wrong.
//!
//! # Stops
//!
//! The wrapper never stops on the stop signals that it receives, which it blocks, because the
//! program may ignore them. Instead, when the supervisor reports that the program stopped, the
//! wrapper stops itself with the same signal, so that the shell sees the job stopped (see
//! [`EventLoop::stop_self`]). On `^Z`, the terminal sends `SIGTSTP` to both the wrapper and the
//! program, but only the program acts on it. The shell continues the job with `SIGCONT` sent to
//! the whole process group, which resumes both the wrapper and the program. When the program is
//! continued in another way, the supervisor sends the wrapper `SIGCONT`. `SIGSTOP` can't be
//! blocked, so the supervisor stops the wrapper with it directly.
//!
//! Two sequences aren't mirrored:
//!
//! - When the stopped program alone gets `SIGCONT`, and exits right away, `waitpid` reports only
//!   the exit. The wrapper then stays stopped, with the exit status on the status channel, until
//!   the shell continues it, for example with `fg`.
//! - When a process sends `SIGSTOP` to the wrapper alone, as an IDE may do to pause the process
//!   that it started, only the wrapper stops, and the program keeps running. The stopped wrapper
//!   forwards no signal, so a `SIGTERM` that follows reaches the program only after a `SIGCONT`.
//!   Without the seccomp layer, the `SIGSTOP` would stop the program. The other stop signals,
//!   which the wrapper blocks, reach the program, see [`Forwarder`].

use std::{
    ffi::OsString,
    io, mem,
    os::{
        fd::{AsFd, BorrowedFd, OwnedFd},
        unix::process::{CommandExt, ExitStatusExt},
    },
};

use anyhow::Context;
use mirrord_command::resolve_command;
use nix::{
    errno::Errno,
    poll::{PollFd, PollFlags, PollTimeout, poll},
    sys::{
        prctl,
        resource::{Resource, setrlimit},
        signal::{SigSet, SigmaskHow, sigprocmask},
        signalfd::{self, SfdFlags},
    },
};

use crate::{
    status::{Answer, ChannelError, Status, WrapperEnd},
    supervisor::launch::RealTimer,
    sys,
};

/// The signals that the wrapper forwards to the program: every signal that a process can catch,
/// because a program can handle any of them in its own way, for example as the `STOPSIGNAL` of its
/// container image, except:
///
/// - `SIGKILL` and `SIGSTOP`, which no process can block or catch. They act on the wrapper, see
///   the module docs for `SIGSTOP`;
/// - `SIGCHLD`, which the kernel sends the wrapper when its own child, the supervisor, exits;
/// - 32 and 33, which glibc and musl keep for their threads, and which glibc doesn't let a
///   process block.
///
/// The real-time signals start at 34 with every libc. musl's `SIGRTMIN` is 35, because musl keeps
/// 34 for its threads too, but a program built with glibc or Go handles 34 like any other
/// real-time signal. Blocking it doesn't hurt the wrapper built with musl, which never makes the
/// calls that send 34 to every thread of the process, like `setuid`.
fn forwarded_signals() -> impl Iterator<Item = libc::c_int> {
    /// The first real-time signal that the libcs leave to the programs.
    const FIRST_FORWARDED_REAL_TIME: libc::c_int = 34;

    let standard =
        (1..32).filter(|&signal| ![libc::SIGKILL, libc::SIGSTOP, libc::SIGCHLD].contains(&signal));
    standard.chain(FIRST_FORWARDED_REAL_TIME..=libc::SIGRTMAX())
}

/// Runs the wrapper, and exits with the program's exit status.
///
/// * `prefix` - the arguments before the role's name with which this executable runs a role, see
///   [`crate::Role::run`].
/// * `command` - the program and its arguments.
pub fn main(prefix: &[&str], command: Vec<OsString>) -> ! {
    mirrord_layer_lib::logging::init_tracing();

    let code = match run(prefix, command) {
        Ok(code) => code,
        Err(error) => {
            tracing::error!(
                error = error.as_ref() as &dyn std::error::Error,
                "wrapper failed"
            );
            eprintln!("mirrord: the seccomp layer's wrapper failed: {error:#}");
            1
        }
    };

    std::process::exit(code)
}

fn run(prefix: &[&str], command: Vec<OsString>) -> anyhow::Result<i32> {
    tracing::info!(?command, "wrapper starting");

    let sigpipe = sys::original_sigpipe();
    // The supervisor is the same executable as the wrapper.
    let mut supervisor = resolve_command(std::env::current_exe()?);
    supervisor
        .args(prefix)
        .args(["supervisor", "--"])
        .args(command);

    // SAFETY: the hook only makes an async-signal-safe call.
    unsafe {
        // `Command` sets `SIGPIPE` to `SIG_DFL` in the child, and the supervisor must know the
        // disposition that the user's program should start with.
        supervisor.pre_exec(move || {
            if libc::signal(libc::SIGPIPE, sigpipe) == libc::SIG_ERR {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let status = supervisor
        .status()
        .context("failed to run the supervisor")?;
    tracing::info!(%status, "supervisor exited");

    Ok(match (status.code(), status.signal()) {
        (Some(code), _) => code,
        (None, Some(signal)) => 128 + signal,
        (None, None) => 1,
    })
}

/// The set of the given signals. Async-signal-safe.
///
/// Built by hand, because nix's `SigSet` can't hold the real-time signals, and musl's `sigaddset`
/// refuses 34, which the wrapper forwards, see [`forwarded_signals`].
fn sigset_of(signals: impl IntoIterator<Item = libc::c_int>) -> SigSet {
    // The kernel's signal set holds the bit `signal - 1` for each signal, in `unsigned long`s.
    // Both supported architectures are little-endian, so the bit is in the byte `(signal - 1) / 8`.
    let mut bytes = [0u8; mem::size_of::<libc::sigset_t>()];
    for signal in signals {
        let bit = (signal - 1) as usize;
        if let Some(byte) = bytes.get_mut(bit / 8) {
            *byte |= 1 << (bit % 8);
        }
    }

    // SAFETY: every value of the bytes is a valid `sigset_t`, of the same size.
    let set =
        unsafe { mem::transmute::<[u8; mem::size_of::<libc::sigset_t>()], libc::sigset_t>(bytes) };
    // SAFETY: the set is initialized.
    unsafe { SigSet::from_sigset_t_unchecked(set) }
}

/// A non-blocking `signalfd` for signals that this process blocks.
struct SignalFd {
    fd: signalfd::SignalFd,
}

impl SignalFd {
    /// Blocks the given signals, and creates a `signalfd` for them.
    fn new(signals: impl IntoIterator<Item = libc::c_int>) -> io::Result<Self> {
        let set = sigset_of(signals);
        sigprocmask(SigmaskHow::SIG_BLOCK, Some(&set), None)?;
        let fd =
            signalfd::SignalFd::with_flags(&set, SfdFlags::SFD_CLOEXEC | SfdFlags::SFD_NONBLOCK)?;

        Ok(Self { fd })
    }
}

/// A signal for the program.
#[derive(Debug, Clone, Copy)]
struct Received {
    signal: libc::c_int,

    /// The sender and the value of a signal that the sender queued with `sigqueue(3)`.
    queued: Option<sys::Queued>,
}

impl Received {
    fn new(info: &libc::signalfd_siginfo) -> Self {
        let queued = (info.ssi_code == libc::SI_QUEUE).then_some(sys::Queued {
            pid: info.ssi_pid as libc::pid_t,
            uid: info.ssi_uid,
            value: info.ssi_ptr,
        });
        Self {
            signal: info.ssi_signo as libc::c_int,
            queued,
        }
    }

    /// Sends the signal to the program, with the sender and the value of a queued signal.
    fn forward(self, pidfd: BorrowedFd<'_>) {
        let Self { signal, queued } = self;
        let result = match queued {
            Some(queued) => sys::pidfd_send_queued_signal(pidfd, signal, queued),
            None => sys::pidfd_send_signal(pidfd, signal),
        };
        match result {
            Ok(()) => tracing::debug!(signal, ?queued, "forwarded the signal"),
            // The forward fails, for example, with `ESRCH` when the program has already exited, and
            // the supervisor will report its status.
            Err(error) => tracing::warn!(signal, %error, "failed to forward the signal"),
        }
    }
}

/// Forwards signals to the program.
struct Forwarder {
    /// The pid of the supervisor, which no other process can get while the wrapper runs, because
    /// the supervisor is the wrapper's child.
    supervisor: libc::pid_t,

    program: Program,
}

/// What the [`Forwarder`] knows of the program.
enum Program {
    /// The supervisor hasn't reported the program's start yet.
    Waiting {
        /// The signals received meanwhile.
        queued: Vec<Received>,
    },

    /// The supervisor reported the program's start.
    Started {
        /// The program's pidfd, which came with [`Status::Started`].
        pidfd: OwnedFd,
    },
}

impl Forwarder {
    fn new(supervisor: libc::pid_t) -> Self {
        Self {
            supervisor,
            program: Program::Waiting { queued: Vec::new() },
        }
    }

    /// Handles a signal that the wrapper received.
    fn handle(&mut self, info: &libc::signalfd_siginfo) {
        /// The signals that a terminal can generate. With `si_code == SI_KERNEL`, they come from
        /// the terminal, which sends them to the whole foreground process group, so the wrapper
        /// doesn't forward them. The wrapper forwards the other signals that the kernel
        /// generates, like the `SIGALRM` that an inherited `ITIMER_REAL` sent before the wrapper
        /// disarmed it, see [`RealTimer`].
        const TTY_SIGNALS: &[libc::c_int] = &[
            libc::SIGINT,
            libc::SIGQUIT,
            libc::SIGTSTP,
            libc::SIGTTIN,
            libc::SIGTTOU,
            libc::SIGWINCH,
            libc::SIGHUP,
            libc::SIGCONT,
        ];

        let received = Received::new(info);
        let signal = received.signal;
        let from_terminal = info.ssi_code == libc::SI_KERNEL && TTY_SIGNALS.contains(&signal);
        // The supervisor sends the wrapper `SIGCONT` after the program has continued. Forwarding it
        // could continue the program after it has stopped again.
        let from_supervisor =
            info.ssi_code == libc::SI_USER && info.ssi_pid == self.supervisor as u32;
        // The kernel names the wrapper itself as the sender of the signals that it sends the
        // wrapper for the wrapper's own syscalls, like the `SIGPIPE` of a write to a closed
        // stdout, which the Rust runtime ignores, and which don't concern the program.
        let from_wrapper = info.ssi_code == libc::SI_USER && info.ssi_pid == std::process::id();
        tracing::debug!(
            signal,
            code = info.ssi_code,
            sender = info.ssi_pid,
            "received a signal"
        );

        match &mut self.program {
            _ if from_supervisor => {
                tracing::debug!(
                    signal,
                    "the signal is from the supervisor, not forwarding it"
                );
            }
            _ if from_wrapper => {
                tracing::debug!(signal, "the signal is for the wrapper, not forwarding it");
            }
            Program::Waiting { queued } => {
                tracing::debug!(signal, "the program hasn't started, queueing the signal");
                queued.push(received);
            }
            Program::Started { .. } if from_terminal => {
                tracing::debug!(
                    signal,
                    "the signal is from the terminal, which sent it to the program too"
                );
            }
            Program::Started { pidfd } => received.forward(pidfd.as_fd()),
        }
    }

    /// Stores the program's pidfd, and forwards the queued signals.
    fn started(&mut self, pid: libc::pid_t, pidfd: OwnedFd) {
        let queued = match &mut self.program {
            Program::Waiting { queued } => mem::take(queued),
            Program::Started { .. } => Vec::new(),
        };
        tracing::info!(pid, ?queued, "the program started");
        for received in queued {
            received.forward(pidfd.as_fd());
        }

        self.program = Program::Started { pidfd };
    }
}

/// Discards the pending signals of the set, which must be blocked. Async-signal-safe.
fn discard_pending(signals: &SigSet) {
    let no_wait = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    while unsafe { libc::sigtimedwait(signals.as_ref(), std::ptr::null_mut(), &no_wait) } > 0 {}
}

/// How the wrapper's [`EventLoop`] ended.
enum Outcome {
    /// The program exited.
    Exited {
        /// The program's exit code.
        code: i32,
    },

    /// The program was killed by a signal.
    Signaled {
        /// The signal that killed the program.
        signal: libc::c_int,
    },

    /// The status channel closed without the program's exit status.
    SupervisorLost,
}

/// Forwards signals, and mirrors the program's state, until the supervisor reports the program's
/// exit.
struct EventLoop<'a> {
    signals: &'a SignalFd,

    /// The wrapper's end of the status channel.
    status: &'a WrapperEnd,

    forwarder: Forwarder,

    /// The signal that stopped the program, when the wrapper must stop too.
    stop: Option<libc::c_int>,

    /// Whether the supervisor reported a message, like the error that it failed with.
    message_reported: bool,
}

impl EventLoop<'_> {
    fn run(&mut self) -> anyhow::Result<Outcome> {
        loop {
            let mut fds = [
                PollFd::new(self.status.as_fd(), PollFlags::POLLIN),
                PollFd::new(self.signals.fd.as_fd(), PollFlags::POLLIN),
            ];
            match poll(&mut fds, PollTimeout::NONE) {
                Ok(_) => {}
                Err(Errno::EINTR) => continue,
                Err(errno) => return Err(errno).context("poll failed"),
            }
            let [status_ready, signals_ready] =
                fds.map(|fd| fd.revents().is_some_and(|revents| !revents.is_empty()));

            // The status first, so that the queued signals are forwarded right away.
            if status_ready {
                let status = self.status.recv().context("failed to receive the status")?;
                if let Some(outcome) = self.on_status(status)? {
                    return Ok(outcome);
                }
            }
            if signals_ready {
                self.drain_signals()?;
            }
            if let Some(signal) = self.stop
                && let Some(outcome) = self.stop_self(signal)?
            {
                return Ok(outcome);
            }
        }
    }

    /// Handles a status from the supervisor. Returns the outcome when the run ended.
    fn on_status(
        &mut self,
        received: Option<(Status, Option<OwnedFd>)>,
    ) -> anyhow::Result<Option<Outcome>> {
        match received {
            Some((Status::Started { pid }, pidfd)) => {
                let pidfd = pidfd.context("the supervisor didn't pass the program's pidfd")?;
                // The signals that came before the status are queued with the others, see the
                // module docs.
                self.drain_signals()?;
                self.forwarder.started(pid, pidfd);
                self.status
                    .send_answer(Answer::Forwarded)
                    .context("failed to answer the supervisor")?;
            }
            Some((Status::Stopped { signal }, _)) => {
                tracing::debug!(signal, "the program stopped");
                // The supervisor stops the wrapper with `SIGSTOP` itself.
                self.stop = (signal != libc::SIGSTOP).then_some(signal);
            }
            Some((Status::Continued, _)) => {
                tracing::debug!("the program continued");
                self.stop = None;
            }
            Some((Status::Exited { code }, _)) => return Ok(Some(Outcome::Exited { code })),
            Some((Status::Signaled { signal }, _)) => {
                return Ok(Some(Outcome::Signaled { signal }));
            }
            Some((Status::Message(message), _)) => {
                tracing::warn!(message, "the supervisor reported a message");
                eprintln!("mirrord: {message}");
                self.message_reported = true;
            }
            None => return Ok(Some(Outcome::SupervisorLost)),
        }

        Ok(None)
    }

    /// Handles all pending signals.
    fn drain_signals(&mut self) -> anyhow::Result<()> {
        while let Some(info) = self
            .signals
            .fd
            .read_signal()
            .context("failed to read the signals")?
        {
            self.forwarder.handle(&info);
        }

        Ok(())
    }

    /// Stops the wrapper with the stop signal that stopped the program, until the wrapper receives
    /// `SIGCONT`. Returns the outcome when the run ended meanwhile.
    ///
    /// The wrapper raises the signal while the signal is blocked, so that it stays pending. It then
    /// handles the statuses that arrived meanwhile, and only then unblocks the signal. A `SIGCONT`
    /// generated after the raise discards the pending signal, or continues the wrapper, and the
    /// supervisor sends one after every [`Status::Continued`]. So when the program continues before
    /// the wrapper stops, the wrapper either sees the status, or doesn't stay stopped.
    ///
    /// Raising the same signal makes the shell report the same reason for the stop as for the
    /// program. The kernel discards it in an orphaned process group, as it does for the program.
    fn stop_self(&mut self, signal: libc::c_int) -> anyhow::Result<Option<Outcome>> {
        let stop_signal = sigset_of([signal]);

        // Raising a stop signal discards a pending `SIGCONT`, which may need forwarding. A
        // `SIGCONT` sent to the wrapper alone between this and the raise is lost.
        self.drain_signals()?;

        unsafe {
            // The supervisor runs already, so the wrapper's dispositions don't matter to it
            // anymore.
            libc::signal(signal, libc::SIG_DFL);
            libc::raise(signal);
        }
        loop {
            match self.status.try_recv() {
                Ok(status) => {
                    if let Some(outcome) = self.on_status(status)? {
                        discard_pending(&stop_signal);
                        return Ok(Some(outcome));
                    }
                }
                Err(ChannelError::Socket(Errno::EAGAIN)) => break,
                Err(error) => return Err(error).context("failed to receive the status"),
            }
        }
        if self.stop.is_none() {
            tracing::debug!(signal, "the program continued meanwhile, not stopping");
            discard_pending(&stop_signal);
            return Ok(None);
        }

        tracing::debug!(signal, "stopping the wrapper");
        let _ = sigprocmask(SigmaskHow::SIG_UNBLOCK, Some(&stop_signal), None);
        let _ = sigprocmask(SigmaskHow::SIG_BLOCK, Some(&stop_signal), None);
        self.stop = None;
        tracing::debug!("the wrapper continued");

        Ok(None)
    }
}

/// Kills the wrapper with the signal, without dumping core.
///
/// The wrapper doesn't dump core, because its core is of no use, so the shell never reports
/// `(core dumped)` for it, even when the program dumped core.
///
/// Returns `128 + signal` when the wrapper survives it.
fn die_by_signal(signal: libc::c_int) -> i32 {
    let _ = setrlimit(Resource::RLIMIT_CORE, 0, 0);
    // A `core_pattern` that pipes the core to a program may ignore the limit.
    let _ = prctl::set_dumpable(false);

    unsafe { libc::signal(signal, libc::SIG_DFL) };
    let _ = sigprocmask(SigmaskHow::SIG_UNBLOCK, Some(&sigset_of([signal])), None);
    unsafe { libc::raise(signal) };

    tracing::warn!(signal, "survived the signal, exiting with 128 + signal");

    128 + signal
}
