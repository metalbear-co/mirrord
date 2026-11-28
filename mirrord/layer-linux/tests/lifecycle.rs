#![cfg(target_os = "linux")]
#![allow(clippy::indexing_slicing)]
//! Tests of the program's lifecycle under the seccomp layer: the startup and its failures, the
//! signals that the wrapper forwards, the exit status, job control and the rules for orphaned
//! process groups, the attributes that the program inherits, and daemons.

mod common;

use std::{
    ffi::{CString, OsStr},
    fs,
    io::{self, Read},
    net::{Ipv4Addr, Shutdown, TcpListener, TcpStream},
    os::{
        fd::{AsFd, AsRawFd},
        unix::{ffi::OsStrExt, process::CommandExt},
    },
    path::Path,
    process::Stdio,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use common::*;
use itertools::Itertools;
use mirrord_config::{LayerConfig, MIRRORD_LAYER_INTPROXY_ADDR};
use mirrord_layer_linux::hidden_loader_variable;
use nix::{
    errno::Errno,
    fcntl::OFlag,
    poll::{PollFd, PollFlags, PollTimeout, poll},
    sys::{
        resource::{Resource, setrlimit},
        signal::{self, SigHandler, SigSet, SigmaskHow, Signal, kill, killpg, sigprocmask},
        wait::{Id, WaitPidFlag, WaitStatus, waitid, waitpid},
    },
    unistd::{AccessFlags, ForkResult, Pid, access, fork, pipe2, read, setpgid, setsid, write},
};
use procfs::{
    FromRead,
    process::{Process, Status},
};
use rstest::rstest;

/// Waits up to `timeout` until the state of the wrapper changes, and returns the new state.
///
/// It waits with `waitid(WEXITED | WSTOPPED | WCONTINUED | WNOWAIT)`. `WNOWAIT` leaves an exit
/// for [`Running::wait`] to reap.
fn wait_state(pid: Pid, timeout: Duration) -> Option<WaitStatus> {
    let flags = WaitPidFlag::WEXITED
        | WaitPidFlag::WSTOPPED
        | WaitPidFlag::WCONTINUED
        | WaitPidFlag::WNOHANG
        | WaitPidFlag::WNOWAIT;

    wait_until(timeout, || {
        match waitid(Id::Pid(pid), flags).expect("waitid") {
            WaitStatus::StillAlive => None,
            status => Some(status),
        }
    })
}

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

/// When the program stops itself, the wrapper stops with the same signal, so that the shell sees
/// the job stopped, and `SIGCONT` to the job resumes both.
#[rstest]
#[case::sigtstp("TSTP", Signal::SIGTSTP)]
#[case::sigstop("STOP", Signal::SIGSTOP)]
fn stop_is_mirrored(#[case] name: &str, #[case] signal: Signal) {
    let dir = RunDir::new();
    let running = dir.start(dir.command(["sh", "-c", &format!("kill -{name} $$; echo continued")]));
    let pid = running.pid;

    match wait_state(pid, Duration::from_secs(10)) {
        Some(WaitStatus::Stopped(_, stop_signal)) if stop_signal == signal => {}
        state => panic!(
            "the wrapper should be stopped by {signal}, and its state is {state:?}\n{}",
            running.kill()
        ),
    }
    killpg(pid, Signal::SIGCONT).expect("continue the job");
    running.wait().expect_code(0).expect_stdout("continued\n");
}

/// When the job gets `SIGTSTP` and the program ignores it, the program keeps running, and so does
/// the wrapper.
#[test]
fn ignored_sigtstp_does_not_stop_the_wrapper() {
    let dir = RunDir::new();
    let running = dir.start(dir.command([
        "sh",
        "-c",
        "trap '' TSTP; echo ready > ready; sleep 1; echo done",
    ]));
    let pid = running.pid;
    wait_until(Duration::from_secs(10), || {
        dir.path().join("ready").exists().then_some(())
    })
    .expect("the program didn't start");
    killpg(pid, Signal::SIGTSTP).expect("stop the job");
    if let Some(WaitStatus::Stopped(..)) = wait_state(pid, Duration::from_millis(500)) {
        let _ = killpg(pid, Signal::SIGCONT);
        panic!(
            "the wrapper stopped, but the program ignores SIGTSTP\n{}",
            running.wait()
        );
    }
    running.wait().expect_code(0).expect_stdout("done\n");
}

/// A stopped job that its exiting shell left behind gets `SIGHUP` and `SIGCONT`, as the kernel
/// sends to newly orphaned process groups, so it doesn't stay stopped forever.
///
/// The "shell" is a child of the test in a session of its own. It runs the wrapper in a process
/// group of its own, stops the job, waits until the wrapper mirrors the stop, writes the wrapper's
/// pid to a pipe and exits.
#[test]
fn stopped_job_left_by_the_shell_is_hung_up() {
    let intproxy = SessionIntproxy::start();
    let dir = RunDir::new();
    let pid_file = dir.path().join("program.pid");
    let script = format!(
        "echo $$ > '{}'; exec sleep 30",
        pid_file.to_str().expect("a UTF-8 path")
    );

    // The test prepares everything that the "shell" needs before the fork, because the child of the
    // multithreaded test may only make async-signal-safe calls.
    let cli = CString::new(cli().as_os_str().as_bytes()).unwrap();
    let args = [
        cli.clone(),
        CString::new("layer-linux").unwrap(),
        CString::new("wrapper").unwrap(),
        CString::new("--").unwrap(),
        CString::new("sh").unwrap(),
        CString::new("-c").unwrap(),
        CString::new(script).unwrap(),
    ];
    let mut argv: Vec<*const libc::c_char> = args.iter().map(|arg| arg.as_ptr()).collect();
    let env = [
        CString::new(format!(
            "PATH={}",
            std::env::var("PATH").unwrap_or_default()
        ))
        .unwrap(),
        CString::new(format!(
            "{MIRRORD_LAYER_INTPROXY_ADDR}={}",
            intproxy.address()
        ))
        .unwrap(),
        CString::new(format!(
            "{}={}",
            LayerConfig::RESOLVED_CONFIG_ENV,
            config().encode().unwrap()
        ))
        .unwrap(),
    ];
    let mut envp: Vec<*const libc::c_char> = env.iter().map(|var| var.as_ptr()).collect();
    envp.push(std::ptr::null());
    argv.push(std::ptr::null());
    let pid_file_c = CString::new(pid_file.as_os_str().as_bytes()).unwrap();

    // The test's write end is closed at the end of the block, so that the read below ends when the
    // shell exits without writing.
    let (read_end, shell) = {
        let (read_end, write_end) = pipe2(OFlag::O_CLOEXEC).expect("pipe2");
        // SAFETY: the child makes async-signal-safe calls only, and never returns.
        match unsafe { fork() }.expect("fork") {
            ForkResult::Parent { child } => (read_end, child),
            ForkResult::Child => unsafe {
                // The "shell" starts a session of its own, like a terminal's shell, so that the
                // process that adopts the wrapper once the shell exits, maybe the test, isn't in
                // the job's session.
                let _ = setsid();
                let job = match fork() {
                    Ok(ForkResult::Child) => {
                        let _ = setpgid(Pid::from_raw(0), Pid::from_raw(0));
                        // nix's `execve` would allocate, which the child must not do.
                        libc::execve(cli.as_ptr(), argv.as_ptr(), envp.as_ptr());
                        libc::_exit(127);
                    }
                    Ok(ForkResult::Parent { child }) => child,
                    Err(..) => libc::_exit(1),
                };
                let _ = setpgid(job, job);

                let pause = libc::timespec {
                    tv_sec: 0,
                    tv_nsec: 10_000_000,
                };
                for _ in 0..1000 {
                    if access(pid_file_c.as_c_str(), AccessFlags::F_OK).is_ok() {
                        break;
                    }
                    libc::nanosleep(&pause, std::ptr::null_mut());
                }

                let _ = killpg(job, Signal::SIGTSTP);
                let wrapper = match waitpid(job, Some(WaitPidFlag::WUNTRACED)) {
                    Ok(WaitStatus::Stopped(..)) => job.as_raw(),
                    _ => -1,
                };
                let _ = write(&write_end, &wrapper.to_ne_bytes());
                libc::_exit(0);
            },
        }
    };

    let mut wrapper = [0; 4];
    let received = read(&read_end, &mut wrapper);
    let wrapper = Pid::from_raw(libc::pid_t::from_ne_bytes(wrapper));
    waitpid(shell, None).expect("wait for the shell");
    assert_eq!(received, Ok(4), "the shell should write the wrapper's pid");
    assert!(wrapper.as_raw() > 0, "the job didn't stop");
    let program = read_pid(&pid_file);

    let hung_up = wait_dead(program) && wait_dead(wrapper);
    if !hung_up {
        kill_tree(wrapper);
        let _ = kill(program, Signal::SIGKILL);
    }
    assert!(hung_up, "the orphaned stopped job wasn't hung up");
}

/// The program inherits the descriptors that the wrapper inherited, but the supervisor doesn't
/// keep them open. So the reader of an inherited pipe reads EOF once the program closes the pipe,
/// although the supervisor keeps running for a background `sleep`.
#[test]
fn inherited_fds_are_not_held() {
    let dir = RunDir::new();
    let (read_end, write_end) = pipe2(OFlag::O_CLOEXEC).expect("pipe2");

    let mut command = dir.command([
        "sh",
        "-c",
        "test -e /proc/self/fd/9 && echo has-fd; exec 9>&-; sleep 3 &",
    ]);
    // The hook owns the test's write end, so that the test's copy is closed with the command, once
    // the wrapper has started.
    // SAFETY: the hook only makes async-signal-safe calls. Only this child inherits the pipe,
    // although the other tests start processes at the same time.
    unsafe {
        command.pre_exec(move || {
            // `dup2` keeps `FD_CLOEXEC` when the pipe already is 9.
            Errno::result(libc::dup2(write_end.as_raw_fd(), 9))?;
            Errno::result(libc::fcntl(9, libc::F_SETFD, 0))?;
            Ok(())
        });
    }
    let outcome = dir.run(command);
    outcome.expect_code(0).expect_stdout("has-fd\n");

    let start = Instant::now();
    let mut pollfd = [PollFd::new(read_end.as_fd(), PollFlags::POLLIN)];
    assert_eq!(
        poll(&mut pollfd, PollTimeout::from(2000u16)),
        Ok(1),
        "the inherited pipe should reach EOF, and didn't after {:?}\n{outcome}",
        start.elapsed()
    );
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

/// A daemon that the program starts keeps running under the layer after the program and the
/// wrapper exit, because the supervisor adopts it. Nothing waits for the daemon: the wrapper exits
/// with the program, and the supervisor holds none of the wrapper's stdio, so `$(mirrord ...)`
/// returns.
#[rstest]
fn daemon_is_adopted_and_served(#[values(Flavor::Glibc, Flavor::Musl, Flavor::Go)] flavor: Flavor) {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in");
    let output = dir.path().join("out");
    fs::write(&input, "daemon input\n").unwrap();

    // The intproxy serves the daemon until the end of the test.
    let intproxy = SessionIntproxy::start();
    let program = app("lifecycle", "daemon", flavor);
    let start = Instant::now();
    // The output goes to pipes, like the output of `$(...)`, which a supervisor that kept the
    // wrapper's stdio would hold open.
    let result = wrapper([program.as_os_str(), input.as_os_str(), output.as_os_str()])
        .env(MIRRORD_LAYER_INTPROXY_ADDR, intproxy.address().to_string())
        .output()
        .expect("run the wrapper");
    let elapsed = start.elapsed();
    assert!(result.status.success(), "{result:?}");
    // The daemon writes its output 2 seconds after the program has exited.
    assert!(
        !output.exists(),
        "the wrapper's output should end before the daemon finishes, and ended after {elapsed:?}"
    );

    let written = wait_until(Duration::from_secs(10), || fs::read_to_string(&output).ok())
        .expect("the daemon didn't write its output");
    let (parent, content) = written.split_once('\n').unwrap();
    assert_eq!(content, "daemon input\n");
    assert!(
        parent.contains("layer-linux supervisor"),
        "the daemon's parent should be the supervisor, and is {parent:?}"
    );
}

/// The wrapper doesn't hold the program's stdout, so the reader sees EOF as soon as the program
/// closes it, while the program still runs, as it would without the layer.
#[test]
fn closed_stdout_reaches_eof() {
    let intproxy = SessionIntproxy::start();
    let mut command = wrapper(["sh", "-c", "echo out; exec >&-; sleep 3"]);
    command
        .env(MIRRORD_LAYER_INTPROXY_ADDR, intproxy.address().to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn().unwrap();

    let start = Instant::now();
    let mut output = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut output)
        .unwrap();
    let elapsed = start.elapsed();

    assert!(child.wait().unwrap().success());
    assert_eq!(output, "out\n");
    assert!(
        elapsed < Duration::from_secs(2),
        "the output should end when the program closes its stdout, and ended {elapsed:?} after the \
         start"
    );
}

/// When the program dies while it's stopped, the supervisor wakes the wrapper, which mirrored the
/// stop, to report the death. Otherwise the wrapper would stay stopped, because nothing continues
/// the job.
#[test]
fn program_killed_while_stopped_ends_the_wrapper() {
    let dir = RunDir::new();
    let pid_file = dir.path().join("program.pid");
    let script = format!(
        "echo $$ > '{}'; kill -STOP $$; echo continued",
        pid_file.to_str().expect("a UTF-8 path")
    );
    let running = dir.start(dir.command(["sh", "-c", &script]));

    match wait_state(running.pid, Duration::from_secs(10)) {
        Some(WaitStatus::Stopped(_, Signal::SIGSTOP)) => {}
        state => panic!(
            "the wrapper should be stopped by SIGSTOP, and its state is {state:?}\n{}",
            running.kill()
        ),
    }
    let program = read_pid(&pid_file);
    kill(program, Signal::SIGKILL).expect("kill the program");

    running
        .wait()
        .expect_signal(Signal::SIGKILL)
        .expect_stdout("");
}

/// When the supervisor can't wait for the program, it fails and says why, rather than waiting
/// forever for the program's exit. The test denies `waitid` with a seccomp filter, as the seccomp
/// profile of a container may.
#[test]
fn failed_wait_is_reported() {
    let dir = RunDir::new();
    let mut command = dir.command(["true"]);
    filter_syscall(&mut command, libc::SYS_waitid, DENY);
    let outcome = dir.run(command);
    outcome.not_timed_out().expect_code(1);
    assert!(
        outcome.stderr().contains("failed to wait for the program"),
        "the wrapper should say that the supervisor failed to wait\n{outcome}"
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

/// When the program is stopped while the intproxy starts its session, and then continued alone,
/// the run continues. The supervisor stops the wrapper with the program, and the stopped wrapper
/// can answer the session's start only once the supervisor has continued it, so the supervisor
/// must keep reaping while it waits for the answer.
///
/// A proxy between the wrapper and the intproxy holds the session's start until the program is
/// stopped.
#[test]
fn stop_during_the_session_start() {
    let intproxy = SessionIntproxy::start();
    let intproxy_address = intproxy.address();
    let held = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let held_address = held.local_addr().unwrap();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let proxy = thread::spawn(move || {
        let (client, _) = held.accept().unwrap();
        let upstream = TcpStream::connect(intproxy_address).unwrap();
        let _ = release_rx.recv();
        let copy = |mut from: TcpStream, mut to: TcpStream| {
            thread::spawn(move || {
                let _ = io::copy(&mut from, &mut to);
                let _ = to.shutdown(Shutdown::Write);
            })
        };
        copy(client.try_clone().unwrap(), upstream.try_clone().unwrap());
        copy(upstream, client);
    });

    let dir = RunDir::new();
    let mut command = dir.command(["true"]);
    command.env(MIRRORD_LAYER_INTPROXY_ADDR, held_address.to_string());
    let running = dir.start(command);
    let program = wait_until(Duration::from_secs(10), || {
        children(running.supervisor()?).next()
    })
    .expect("the supervisor forks the program");

    kill(program, Signal::SIGSTOP).expect("stop the program");
    match wait_state(running.pid, Duration::from_secs(10)) {
        Some(WaitStatus::Stopped(_, Signal::SIGSTOP)) => {}
        state => panic!(
            "the wrapper should be stopped by SIGSTOP, and its state is {state:?}\n{}",
            running.kill()
        ),
    }
    release_tx.send(()).unwrap();
    // The supervisor reports the session's start to the stopped wrapper, and waits for its answer.
    // Nothing shows when it waits, so the test gives it time.
    thread::sleep(Duration::from_millis(500));
    kill(program, Signal::SIGCONT).expect("continue the program");

    running.wait().expect_code(0);
    proxy.join().unwrap();
}

/// The process that executes the wrapper hides the dynamic loader's variables from the supervisor
/// under the prefix `MIRRORD_LAYER_LINUX_HIDDEN_`, and the supervisor reveals them for the
/// program. A user's variable whose name starts with this prefix keeps its name, because it's
/// hidden too, under the prefix repeated. Otherwise the variable whose name is only the prefix
/// would get an empty name, which `set_var` refuses with a panic, the variable whose name is the
/// prefix followed by `PATH` would replace the program's `PATH`, and the one whose name is the
/// prefix followed by a loader's variable would lose its prefix.
#[test]
fn user_variables_with_the_hidden_prefix_keep_their_names() {
    const PREFIX: &str = "MIRRORD_LAYER_LINUX_HIDDEN_";
    let variables = [
        (PREFIX.to_owned(), "empty"),
        (format!("{PREFIX}PATH"), "/example"),
        (format!("{PREFIX}LD_MIRRORD_TEST"), "prefixed"),
        ("LD_MIRRORD_TEST".to_owned(), "loader"),
    ];

    let dir = RunDir::new();
    let app = app("basic", "cat", Flavor::Musl);
    let mut command = dir.command([app.as_os_str(), "/proc/self/environ".as_ref()]);
    for (name, value) in &variables {
        let hidden_name =
            hidden_loader_variable(OsStr::new(name)).expect("each of the names is hidden");
        command.env(hidden_name, value);
    }
    let outcome = dir.run(command);
    outcome.expect_code(0);

    let environ = outcome.stdout.split('\0').collect_vec();
    for (name, value) in &variables {
        let expected = format!("{name}={value}");
        assert!(
            environ.contains(&expected.as_str()),
            "the program should get {expected}\n{outcome}"
        );
    }
    assert!(
        !environ.contains(&"PATH=/example"),
        "the program's PATH shouldn't be replaced\n{outcome}"
    );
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

/// A job that is orphaned from the start, like one that `setsid` runs, doesn't stop on `SIGTSTP`,
/// as without the layer, because the kernel discards `SIGTSTP` in an orphaned process group.
#[test]
fn orphaned_job_ignores_sigtstp() {
    let dir = RunDir::new();
    // The command doesn't come from `RunDir::command`, whose process group of its own would keep
    // `setsid` from working.
    let mut command = wrapper(["sh", "-c", "kill -TSTP $$; echo continued"]);
    command
        .current_dir(dir.path())
        .stdin(Stdio::null())
        .stdout(fs::File::create(dir.path().join("stdout")).unwrap())
        .stderr(fs::File::create(dir.path().join("stderr")).unwrap());
    // SAFETY: the hook only makes an async-signal-safe call.
    unsafe {
        command.pre_exec(|| {
            setsid()?;
            Ok(())
        });
    }

    dir.start(command)
        .timeout(Duration::from_secs(10))
        .wait()
        .expect_code(0)
        .expect_stdout("continued\n");
}

/// A process of the program that is stopped after its process group has become orphaned stays
/// stopped, as without the layer, because the kernel sends `SIGHUP` and `SIGCONT` only to a group
/// that becomes orphaned while it has stopped members.
#[test]
fn later_stop_in_an_orphaned_job_is_kept() {
    let dir = RunDir::new();
    let pid_file = dir.path().join("daemon.pid");
    let script = format!(
        "sleep 30 & echo $! > '{}'",
        pid_file.to_str().expect("a UTF-8 path")
    );
    // The job, the wrapper's process group, is orphaned once the wrapper exits.
    dir.run(dir.command(["sh", "-c", &script])).expect_code(0);
    let daemon = read_pid(&pid_file);

    kill(daemon, Signal::SIGSTOP).expect("stop the daemon");
    let stopped = wait_until(Duration::from_secs(10), || {
        (state(daemon) == Some('T')).then_some(())
    });
    // Nothing happens that the test could wait for, so it waits longer than a `SIGHUP` and a
    // `SIGCONT` would take to reach the daemon.
    thread::sleep(Duration::from_secs(2));
    let state = state(daemon);
    let _ = kill(daemon, Signal::SIGKILL);
    assert!(stopped.is_some(), "the daemon didn't stop");
    assert_eq!(
        state,
        Some('T'),
        "the stopped daemon was continued or killed"
    );
}
