use core::assert_matches;
use std::{
    fs::{self, File},
    io::{Read, Write},
    mem,
    panic::{self, AssertUnwindSafe},
    sync::mpsc,
    time::{Duration, Instant},
};

use nix::{
    sys::{
        resource::{Resource, getrlimit, setrlimit},
        signal::{self, SigAction},
        wait::WaitPidFlag,
    },
    unistd::{ForkResult, fork, gettid},
};
use rstest::rstest;
use serde::de::DeserializeOwned;

use super::*;

/// Waits up to `timeout` for the child `pid` to exit, and reaps it. Returns whether it exited.
fn reap_within(pid: Pid, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if waitpid(pid, Some(WaitPidFlag::WNOHANG)).is_ok_and(|status| status.pid().is_some()) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(1));
    }

    false
}

/// The child of the stopped process `runner`, when the child waits in its trapped `getppid`.
fn trapped_child(runner: Pid) -> Option<Pid> {
    let children = fs::read_to_string(format!("/proc/{runner}/task/{runner}/children")).ok()?;
    let child = children.split_whitespace().next()?.parse().ok()?;
    let syscall = fs::read_to_string(format!("/proc/{child}/syscall")).ok()?;
    let nr: libc::c_long = syscall.split_whitespace().next()?.parse().ok()?;

    (nr == libc::SYS_getppid).then_some(Pid::from_raw(child))
}

/// The probe's child dies with the probe, rather than waiting forever in its trapped syscall,
/// which its own copy of the listener keeps waiting for a reply that only the probe gives.
///
/// The test runs the probe in a process of its own, which it stops at various times until the
/// probe's child waits in the trapped syscall, and then kills. The test is a child subreaper, so
/// that the probe's child becomes the test's child, which the test can wait for.
#[test]
fn child_dies_with_the_probe() {
    prctl::set_child_subreaper(true).unwrap();
    for attempt in 0..2000u64 {
        // SAFETY: the test accepts that the runner, the child of a multithreaded process, could
        // wait forever for a lock that another thread of the test held during the fork.
        let runner = match unsafe { fork() }.unwrap() {
            ForkResult::Parent { child } => child,
            ForkResult::Child => {
                // The result doesn't matter, only the child's fate.
                let _ = probe();
                unsafe { libc::_exit(0) }
            }
        };

        std::thread::sleep(Duration::from_micros(attempt % 100 * 10));
        let _ = kill(runner, Signal::SIGSTOP);
        // The runner may have exited, and been reaped, before it stopped.
        let stopped = matches!(
            waitpid(runner, Some(WaitPidFlag::WUNTRACED)),
            Ok(WaitStatus::Stopped(..))
        );
        let child = stopped.then(|| trapped_child(runner)).flatten();
        if stopped {
            let _ = kill(runner, Signal::SIGKILL);
            let _ = waitpid(runner, None);
        }

        let Some(child) = child else {
            // The probe's child, if any, exits by itself, or becomes the test's child.
            while waitpid(None, Some(WaitPidFlag::WNOHANG))
                .is_ok_and(|status| status.pid().is_some())
            {}
            continue;
        };
        let died = reap_within(child, Duration::from_secs(5));
        if !died {
            let _ = kill(child, Signal::SIGKILL);
            reap_within(child, Duration::from_secs(5));
        }
        assert!(died, "the probe's child outlived the probe");
        return;
    }
    panic!("the probe's child never waited in its trapped syscall when the test looked");
}

/// What a test learns of the probe's result in a child process, see [`in_child`].
#[derive(Debug, Serialize, Deserialize)]
enum Probed {
    Passed,

    Failed {
        /// The step that failed, see [`ProbeError`].
        step: String,

        /// The errno of the failure's cause, if it has one.
        errno: Option<i32>,

        /// Whether the failure comes with a hint, see [`ProbeError::hint`].
        hint: bool,
    },
}

impl From<Result<(), ProbeError>> for Probed {
    fn from(result: Result<(), ProbeError>) -> Self {
        match result {
            Ok(()) => Self::Passed,
            Err(error) => Self::Failed {
                step: error.step.to_owned(),
                errno: error.cause.errno().map(|errno| errno as i32),
                hint: error.hint.is_some(),
            },
        }
    }
}

/// Runs `body` in a child process, and returns its result, which the child sends back encoded
/// with `bincode`. Fails when the child doesn't send it within 20 seconds, and then kills the
/// child.
fn in_child<T: Serialize + DeserializeOwned>(body: impl FnOnce() -> T) -> T {
    // The test's copy of the child's end closes at the end of the block, so that the test reads EOF
    // when the child dies.
    let (child, mut socket) = {
        let (socket, child_socket) = UnixStream::pair().unwrap();
        // SAFETY: the test accepts that the child of a multithreaded process could wait forever
        // for a lock that another thread of the test held during the fork.
        let child = match unsafe { fork() }.unwrap() {
            ForkResult::Parent { child } => child,
            ForkResult::Child => {
                // A panic must not unwind into the test harness of the child.
                let sent = panic::catch_unwind(AssertUnwindSafe(body)).is_ok_and(|result| {
                    bincode::serde::encode_to_vec(result, bincode::config::standard())
                        .is_ok_and(|encoded| (&child_socket).write_all(&encoded).is_ok())
                });
                // SAFETY: `_exit` ends the child without running anything of the test's.
                unsafe { libc::_exit(if sent { 0 } else { 1 }) }
            }
        };
        (child, socket)
    };

    socket
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let mut encoded = Vec::new();
    let read = socket.read_to_end(&mut encoded);
    if read.is_err() {
        let _ = kill(child, Signal::SIGKILL);
    }
    let status = waitpid(child, None);
    assert_matches!(
        (read, status),
        (Ok(_), Ok(WaitStatus::Exited(_, 0))),
        "the child should report its result in time"
    );

    let (result, _) =
        bincode::serde::decode_from_slice(&encoded, bincode::config::standard()).unwrap();

    result
}

/// Runs the probe in a child process with a seccomp filter that makes the `denied` syscalls fail
/// with `EPERM`, and returns its result.
///
/// * `denied` - each denied syscall, with the first argument that it's denied for, or [`None`] to
///   deny it for every argument.
fn probe_with_denied(denied: &[(libc::c_long, Option<libc::c_int>)]) -> Probed {
    /// The offset of the low half of the first argument in `seccomp_data`, on a little-endian
    /// machine.
    const FIRST_ARG: u32 = mem::offset_of!(libc::seccomp_data, args) as u32;

    let mut program = Vec::new();
    for &(syscall, first_arg) in denied {
        program.push(filter::stmt(filter::LOAD, filter::DATA_NR));
        match first_arg {
            Some(first_arg) => {
                program.push(filter::jump(filter::JEQ, syscall as u32, 0, 3));
                program.push(filter::stmt(filter::LOAD, FIRST_ARG));
                program.push(filter::jump(filter::JEQ, first_arg as u32, 0, 1));
            }
            None => program.push(filter::jump(filter::JEQ, syscall as u32, 0, 1)),
        }
        program.push(filter::stmt(
            filter::RET,
            libc::SECCOMP_RET_ERRNO | libc::EPERM as u32,
        ));
    }
    program.push(filter::stmt(filter::RET, libc::SECCOMP_RET_ALLOW));

    in_child(|| {
        let fprog = libc::sock_fprog {
            len: program.len() as u16,
            filter: program.as_ptr().cast_mut(),
        };
        // This filter has no listener. The probe's child installs its own, with a listener, on
        // top of it.
        prctl::set_no_new_privs().unwrap();
        // SAFETY: `fprog` points to the program, which lives through the call.
        let installed = unsafe {
            libc::syscall(
                libc::SYS_seccomp,
                libc::SECCOMP_SET_MODE_FILTER,
                0,
                &raw const fprog,
            )
        };
        assert_eq!(installed, 0, "the filter should be installed");

        Probed::from(probe())
    })
}

/// The probe fails, and names the step, when the machine denies a syscall that the seccomp layer
/// needs.
#[rstest]
// `waitid`, with which the supervisor learns the program's state.
#[case::waitid(&[(libc::SYS_waitid, None)], "waitid")]
// `pidfd_send_signal`, with which the wrapper forwards signals to the program.
#[case::pidfd_send_signal(&[(libc::SYS_pidfd_send_signal, None)], "pidfd_send_signal")]
// `setpgid`, with which the wrapper and the supervisor move processes between process groups.
#[case::setpgid(&[(libc::SYS_setpgid, None)], "setpgid")]
// `setsid`, with which the supervisor starts a session of its own.
#[case::setsid(&[(libc::SYS_setsid, None)], "setsid")]
// `PR_SET_CHILD_SUBREAPER`, with which the supervisor adopts the program's orphaned processes.
#[case::subreaper(
    &[(libc::SYS_prctl, Some(libc::PR_SET_CHILD_SUBREAPER))],
    "PR_SET_CHILD_SUBREAPER"
)]
// `PR_SET_NO_NEW_PRIVS`, rather than the install of the filter, which the child never tried.
#[case::no_new_privs(&[(libc::SYS_prctl, Some(libc::PR_SET_NO_NEW_PRIVS))], "PR_SET_NO_NEW_PRIVS")]
// `pidfd_getfd`, rather than waiting forever for the probe's child, when the machine denies
// `kill` too, with which the probe would end the child that waits in its trapped syscall.
#[case::pidfd_getfd_and_kill(
    &[(libc::SYS_pidfd_getfd, None), (libc::SYS_kill, None)],
    "pidfd_getfd"
)]
fn probe_names_the_denied_step(
    #[case] denied: &[(libc::c_long, Option<libc::c_int>)],
    #[case] step: &str,
) {
    assert_matches!(
        probe_with_denied(denied),
        Probed::Failed { step: failed, .. } if failed.contains(step)
    );
}

/// The probe passes when `SIGCHLD` is ignored, with which the kernel would reap its child itself,
/// and leaves `SIGCHLD` ignored for the roles that run after it.
#[test]
fn probe_passes_with_sigchld_ignored() {
    let (probed, still_ignored) = in_child(|| {
        // SAFETY: `SIG_IGN` runs no code in the child.
        unsafe { signal::signal(Signal::SIGCHLD, signal::SigHandler::SigIgn) }.unwrap();
        let probed = Probed::from(probe());
        // SAFETY: `SIG_IGN` runs no code, and setting it again reads the previous disposition.
        let disposition = unsafe { signal::signal(Signal::SIGCHLD, signal::SigHandler::SigIgn) };

        (
            probed,
            matches!(disposition, Ok(signal::SigHandler::SigIgn)),
        )
    });

    assert_matches!(probed, Probed::Passed);
    assert!(still_ignored, "SIGCHLD isn't ignored anymore");
}

/// A step that fails for a reason that the machine doesn't decide, like `EMFILE`, gets no hint
/// about what the machine lacks.
#[test]
fn probe_gives_no_hint_for_emfile() {
    let probed = in_child(|| {
        // The probe can create its socket pair, but no descriptor after it.
        let limit = {
            let pair = [
                File::open("/dev/null").unwrap(),
                File::open("/dev/null").unwrap(),
            ];
            pair.iter().map(AsRawFd::as_raw_fd).max().unwrap() + 1
        };
        let (_, hard) = getrlimit(Resource::RLIMIT_NOFILE).unwrap();
        setrlimit(Resource::RLIMIT_NOFILE, limit as libc::rlim_t, hard).unwrap();

        Probed::from(probe())
    });

    assert_matches!(
        probed,
        Probed::Failed {
            errno: Some(libc::EMFILE),
            hint: false,
            ..
        }
    );
}

/// The probe's waits for its child continue when a signal interrupts them, as a stop and a
/// `SIGCONT` would, rather than failing the step.
#[test]
fn waits_survive_a_signal() {
    extern "C" fn ignore(_: libc::c_int) {}

    // The handler has no `SA_RESTART`, so that the signal interrupts the wait.
    let handler = SigAction::new(
        signal::SigHandler::Handler(ignore),
        signal::SaFlags::empty(),
        SigSet::empty(),
    );
    // SAFETY: the handler does nothing.
    unsafe { sigaction(Signal::SIGUSR1, &handler) }.unwrap();

    let (waiting_tx, waiting_rx) = mpsc::channel();
    let (writer, reader) = UnixStream::pair().unwrap();
    let waiter = thread::spawn(move || {
        waiting_tx.send(gettid()).unwrap();
        wait_readable(reader.as_fd())
    });
    let tid = waiting_rx.recv().unwrap();
    // The signal may come before the wait starts, which the test can't tell, so the test sends it
    // a few times.
    for _ in 0..10 {
        thread::sleep(Duration::from_millis(10));
        // SAFETY: `tid` is a thread of this process, which waits for the write below.
        unsafe {
            libc::syscall(
                libc::SYS_tgkill,
                std::process::id(),
                tid.as_raw(),
                libc::SIGUSR1,
            )
        };
    }
    (&writer).write_all(&[1]).unwrap();

    assert_matches!(waiter.join().unwrap(), Ok(()));
}
