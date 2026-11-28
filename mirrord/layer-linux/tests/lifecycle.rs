#![cfg(target_os = "linux")]
#![allow(clippy::indexing_slicing)]
//! Tests of the program's lifecycle under the seccomp layer: the startup and its failures, the
//! signals that the wrapper forwards, the exit status, job control and the rules for orphaned
//! process groups, the attributes that the program inherits, and daemons.

mod common;

use std::{
    fs,
    os::unix::process::CommandExt,
    path::Path,
    thread,
    time::{Duration, Instant},
};

use common::*;
use nix::{
    errno::Errno,
    sys::{
        resource::{Resource, setrlimit},
        signal::{self, SigHandler, SigSet, SigmaskHow, Signal, kill, sigprocmask},
    },
    unistd::Pid,
};
use procfs::{
    FromRead,
    process::{Process, Status},
};
use rstest::rstest;

/// The mask of the signals in the format of `/proc/<pid>/status`, whose bit `n - 1` stands for the
/// signal `n`.
fn signal_mask(signals: &[Signal]) -> u64 {
    signals
        .iter()
        .fold(0, |mask, &signal| mask | 1 << (signal as libc::c_int - 1))
}

/// Waits up to 10 seconds until the program writes its pid to the file.
fn read_pid(file: &Path) -> Pid {
    wait_until(Duration::from_secs(10), || {
        fs::read_to_string(file).ok()?.trim().parse().ok()
    })
    .map(Pid::from_raw)
    .unwrap_or_else(|| panic!("{} wasn't written", file.display()))
}

/// When a signal kills the program, the same signal kills the wrapper, in each build of the
/// program. The wrapper doesn't exit with a code like a shell's `128 + signal` instead, because a
/// caller can't tell that code from an exit of the program.
#[rstest]
fn wrapper_dies_by_the_program_s_signal(
    #[values(Flavor::Glibc, Flavor::Musl, Flavor::Go)] flavor: Flavor,
    #[values(Signal::SIGTERM, Signal::SIGINT, Signal::SIGKILL)] signal: Signal,
) {
    let dir = RunDir::new();
    let program = app("lifecycle", "raise-signal", flavor);
    dir.run(dir.command([
        program.as_os_str(),
        (signal as libc::c_int).to_string().as_ref(),
    ]))
    .expect_signal(signal);
}

/// The wrapper prints a failure of the supervisor during the startup, and the program never runs.
///
/// A low `RLIMIT_NOFILE` makes the supervisor run out of descriptors. The limit at which it fails
/// depends on the implementation, so the test tries a range of limits, and expects at least one of
/// them to make the supervisor fail. With every limit, the run either works or fails with the exit
/// code 1 before the program runs. With the lowest limits, the wrapper itself fails, or the
/// supervisor fails before it can report anything, so not every failed run has a report. When the
/// supervisor reports its error, the wrapper doesn't add its own message.
#[test]
fn supervisor_error_is_reported() {
    let mut reported = Vec::new();
    for limit in 4..=64u64 {
        let dir = RunDir::new();
        let mut command = dir.command(["echo", "hi"]);
        // SAFETY: the hook only makes an async-signal-safe call.
        unsafe {
            command.pre_exec(move || {
                setrlimit(Resource::RLIMIT_NOFILE, limit, limit)?;
                Ok(())
            });
        }
        let outcome = dir.run(command);
        if outcome.status.code() == Some(0) {
            outcome.expect_stdout("hi\n");
            continue;
        }
        outcome.expect_code(1).expect_stdout("");
        let stderr = outcome.stderr();
        if stderr.contains("supervisor failed") {
            assert!(
                !stderr.contains("unexpectedly"),
                "RLIMIT_NOFILE {limit}: the supervisor reported its error, so the wrapper \
                 shouldn't add its own\n{outcome}"
            );
            reported.push(limit);
        }
    }
    assert!(
        !reported.is_empty(),
        "at least one RLIMIT_NOFILE in 4..=64 should make the supervisor report its error"
    );
    println!("the supervisor reported errors with RLIMIT_NOFILE {reported:?}");
}

/// Killing the wrapper during the startup leaves no process behind. The supervisor then fails to
/// report the start to the wrapper, and so it kills the program before the program is executed.
#[test]
fn wrapper_killed_during_startup() {
    for iteration in 0..10 {
        let dir = RunDir::new();
        let running = dir.start(dir.command(["true"]));
        let pid = running.pid;
        // The loop spins rather than polling with `wait_until`, whose interval would often miss
        // the startup.
        let deadline = Instant::now() + Duration::from_secs(10);
        let tree = loop {
            let tree = descendants(pid);
            if tree.len() >= 2 || Instant::now() > deadline {
                break tree;
            }
            thread::yield_now();
        };
        kill(pid, Signal::SIGKILL).expect("kill the wrapper");
        running.wait();
        for pid in tree {
            assert!(
                wait_dead(pid),
                "the process {pid} survived the wrapper (iteration {iteration})"
            );
        }
    }
}

/// A signal that the wrapper receives during the startup reaches the program, however early the
/// signal comes, and the wrapper reports the program's status rather than a failure.
#[test]
fn sigterm_during_startup() {
    for iteration in 0..20 {
        let dir = RunDir::new();
        let running = dir.start(dir.command(["sleep", "5"]));
        thread::sleep(Duration::from_micros(500 * iteration));
        kill(running.pid, Signal::SIGTERM).expect("terminate the wrapper");
        running.wait().expect_signal(Signal::SIGTERM);
    }
}

/// The program gets the `ITIMER_REAL` that the wrapper inherited, so that it can cancel the timer,
/// as it could without the layer. The `SIGALRM` comes from the program's own timer, with the
/// kernel's `SI_KERNEL` as its code, rather than from the wrapper, which would send it with
/// `SI_USER`.
#[test]
fn inherited_timer_moves_to_the_program() {
    let dir = RunDir::new();
    let program = app("lifecycle", "signal-info", Flavor::Glibc);
    let mut command = dir.command([program.as_os_str(), libc::SIGALRM.to_string().as_ref()]);
    // SAFETY: the hook only makes an async-signal-safe call.
    unsafe {
        command.pre_exec(|| {
            // Timers survive `execve`.
            let timer = libc::itimerval {
                it_interval: libc::timeval {
                    tv_sec: 0,
                    tv_usec: 0,
                },
                it_value: libc::timeval {
                    tv_sec: 1,
                    tv_usec: 0,
                },
            };
            Errno::result(libc::setitimer(
                libc::ITIMER_REAL,
                &timer,
                std::ptr::null_mut(),
            ))?;
            Ok(())
        });
    }
    dir.run(command)
        .expect_code(0)
        .expect_stdout_contains(&format!(
            "SIGINFO signal={} code={} pid=0",
            libc::SIGALRM,
            libc::SI_KERNEL
        ));
}

/// The wrapper forwards every signal that a program can catch, rather than dying by it or ignoring
/// it, because the program may handle any signal, for example as the `STOPSIGNAL` of its container
/// image. The cases are a real-time signal and standard signals that a terminal never sends:
/// `SIGPWR`, whose default action kills a process, and `SIGURG`, whose default action is to ignore
/// it.
#[rstest]
#[case::real_time(libc::SIGRTMIN() + 3)]
#[case::sigpwr(libc::SIGPWR)]
#[case::sigurg(libc::SIGURG)]
fn signal_is_forwarded(#[case] signal: libc::c_int) {
    let dir = RunDir::new();
    let running = dir.start(dir.command([
        "sh",
        "-c",
        &format!("trap 'echo stopping; exit 7' {signal}; echo ready > ready; sleep 5 & wait"),
    ]));
    wait_until(Duration::from_secs(10), || {
        dir.path().join("ready").exists().then_some(())
    })
    .expect("the program didn't start");

    Errno::result(unsafe { libc::kill(running.pid.as_raw(), signal) }).expect("send the signal");
    running.wait().expect_code(7).expect_stdout("stopping\n");
}

/// A signal that a process queues with `sigqueue` reaches the program with its value and its
/// sender, even when the wrapper queues it until the program starts. In that case the test blocks
/// the signal in the wrapper, and so in the program from its start, because the program would
/// otherwise die by the signal before it can handle it. The test itself is the sender.
#[rstest]
fn queued_signal_keeps_its_value(#[values(false, true)] at_startup: bool) {
    let signal = libc::SIGRTMIN() + 2;
    let dir = RunDir::new();
    let program = app("lifecycle", "signal-info", Flavor::Glibc);
    let mut command = dir.command([program.as_os_str(), signal.to_string().as_ref()]);
    if at_startup {
        // SAFETY: the hook only makes async-signal-safe calls.
        unsafe {
            command.pre_exec(move || {
                let mut set: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                libc::sigaddset(&mut set, signal);
                Errno::result(libc::sigprocmask(
                    libc::SIG_BLOCK,
                    &set,
                    std::ptr::null_mut(),
                ))?;
                Ok(())
            });
        }
    }
    let mut running = dir.start(command);
    if !at_startup {
        running
            .wait_for_line("READY", Duration::from_secs(10))
            .expect("the program didn't start");
    }

    // The `int` of the `sigval` union is the low half of its pointer on the little-endian machines
    // that the tests run on.
    let value = libc::sigval {
        sival_ptr: std::ptr::without_provenance_mut(12345),
    };
    // SAFETY: the call only reads its arguments.
    Errno::result(unsafe { libc::sigqueue(running.pid.as_raw(), signal, value) })
        .expect("queue the signal");

    running
        .wait()
        .expect_code(0)
        .expect_stdout_contains(&format!(
            "SIGINFO signal={signal} code={} pid={} value=12345\n",
            libc::SI_QUEUE,
            std::process::id()
        ));
}

/// The program gets the signal dispositions that the wrapper was executed with. The wrapper and
/// the supervisor change some dispositions for themselves: as Rust programs, both ignore
/// `SIGPIPE`, the supervisor ignores `SIGTTIN` and `SIGTTOU`, and both set `SIGCHLD` to its
/// default action.
#[rstest]
#[case::none(&[])]
#[case::some(&[Signal::SIGPIPE, Signal::SIGTTOU, Signal::SIGHUP])]
#[case::sigttin(&[Signal::SIGTTIN])]
#[case::sigchld(&[Signal::SIGCHLD])]
fn dispositions_are_restored(#[case] ignored: &'static [Signal]) {
    let dir = RunDir::new();
    // The command has no shell, which would wait for `cat` with `SIGCHLD` ignored.
    let mut command = dir.command(["cat", "/proc/self/status"]);
    // SAFETY: the hook only makes async-signal-safe calls.
    unsafe {
        command.pre_exec(move || {
            for &signal in ignored {
                signal::signal(signal, SigHandler::SigIgn)?;
            }
            Ok(())
        });
    }
    let outcome = dir.run(command);
    outcome.expect_code(0);
    let ignored_now = Status::from_read(outcome.stdout.as_bytes())
        .unwrap_or_else(|error| panic!("failed to parse the program's status: {error}\n{outcome}"))
        .sigign;
    let checked = signal_mask(&[
        Signal::SIGPIPE,
        Signal::SIGTTIN,
        Signal::SIGTTOU,
        Signal::SIGHUP,
        Signal::SIGCHLD,
    ]);
    assert_eq!(
        ignored_now & checked,
        signal_mask(ignored),
        "of the signals {checked:#x}, the program should ignore {:#x}, but it ignores the \
         signals {ignored_now:#x}\n{outcome}",
        signal_mask(ignored)
    );
}

/// When something kills the wrapper, as an IDE does when it stops the program with `SIGKILL`, the
/// supervisor kills the program, as the signal would have without the layer.
#[test]
fn killed_wrapper_takes_the_program_along() {
    let dir = RunDir::new();
    let pid_file = dir.path().join("program.pid");
    let script = format!(
        "echo $$ > '{}'; exec sleep 30",
        pid_file.to_str().expect("a UTF-8 path")
    );
    let running = dir.start(dir.command(["sh", "-c", &script]));
    let program = read_pid(&pid_file);

    kill(running.pid, Signal::SIGKILL).expect("kill the wrapper");
    running.wait().expect_signal(Signal::SIGKILL);
    let killed = wait_dead(program);
    if !killed {
        let _ = kill(program, Signal::SIGKILL);
    }
    assert!(killed, "the program survived the wrapper");
}

/// When the supervisor dies, the wrapper says how, and kills the program, which can't run without
/// the supervisor. This works even when the wrapper is executed with `SIGCHLD` ignored, which
/// would make the kernel reap the supervisor itself.
#[rstest]
fn killed_supervisor_is_reported(#[values(false, true)] sigchld_ignored: bool) {
    let dir = RunDir::new();
    let pid_file = dir.path().join("program.pid");
    let script = format!(
        "echo $$ > '{}'; exec sleep 30",
        pid_file.to_str().expect("a UTF-8 path")
    );
    let mut command = dir.command(["sh", "-c", &script]);
    if sigchld_ignored {
        // SAFETY: the hook only makes an async-signal-safe call.
        unsafe {
            command.pre_exec(|| {
                signal::signal(Signal::SIGCHLD, SigHandler::SigIgn)?;
                Ok(())
            });
        }
    }
    let running = dir.start(command);
    let program = read_pid(&pid_file);
    let supervisor = running.supervisor().expect("the supervisor runs");
    // Until `sleep` waits, it makes trapped syscalls, which fail without the supervisor and would
    // end the program anyway.
    wait_until(Duration::from_secs(10), || {
        let wchan = Process::new(program.as_raw())
            .and_then(|program| program.wchan())
            .ok()?;
        wchan.contains("nanosleep").then_some(())
    })
    .expect("the program sleeps");

    kill(supervisor, Signal::SIGKILL).expect("kill the supervisor");
    let outcome = running.wait();
    let killed = wait_dead(program);
    if !killed {
        let _ = kill(program, Signal::SIGKILL);
    }
    outcome.expect_code(1);
    assert!(
        outcome
            .stderr()
            .contains("supervisor died unexpectedly (signal: 9"),
        "the wrapper should say how the supervisor died\n{outcome}"
    );
    assert!(killed, "the program survived the supervisor");
}

/// The program gets the signal mask that the wrapper was executed with, although the wrapper
/// blocks the signals that it forwards, and the supervisor unblocks all signals.
#[test]
fn signal_mask_is_inherited() {
    let blocked = [Signal::SIGTERM, Signal::SIGPROF];
    let dir = RunDir::new();
    let mut command = dir.command(["cat", "/proc/self/status"]);
    let set: SigSet = blocked.into_iter().collect();
    // SAFETY: the hook only makes async-signal-safe calls.
    unsafe {
        command.pre_exec(move || {
            sigprocmask(SigmaskHow::SIG_BLOCK, Some(&set), None)?;
            Ok(())
        });
    }

    let outcome = dir.run(command);
    outcome.expect_code(0);
    let mask = Status::from_read(outcome.stdout.as_bytes())
        .unwrap_or_else(|error| panic!("failed to parse the program's status: {error}\n{outcome}"))
        .sigblk;
    let expected = signal_mask(&blocked);
    assert_eq!(
        mask, expected,
        "the blocked signals are {mask:#x}, which should be {expected:#x}\n{outcome}"
    );
}
