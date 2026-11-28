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
    sys::{
        resource::{Resource, setrlimit},
        signal::{self, SigHandler, Signal, kill},
    },
    unistd::Pid,
};
use procfs::process::Process;
use rstest::rstest;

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
