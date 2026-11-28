use std::{
    io::Write,
    mem,
    os::unix::process::CommandExt,
    process::{Child, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use mirrord_command::resolve_command;
use nix::{
    errno::Errno,
    sys::{
        signal::{Signal, kill},
        wait::waitpid,
    },
    unistd::{ForkResult, Pid, fork, pause},
};

use super::*;

/// Starts `sleep` from a copy of its executable at `path`, without the randomization of the
/// address space, with the same arguments and environment for every path.
fn sleep_without_randomization(path: &Path) -> Child {
    let mut command = resolve_command(path);
    command.arg0("sleep").arg("30").env_clear();
    // SAFETY: the hook makes only a syscall.
    unsafe {
        command.pre_exec(|| {
            Errno::result(libc::personality(libc::ADDR_NO_RANDOMIZE as libc::c_ulong))?;
            Ok(())
        });
    }

    command.spawn().unwrap()
}

/// Without the randomization of the address space, as under a debugger, two programs executed
/// with paths, arguments and environments of the same sizes have the same layout of their
/// arguments. The supervisor still tells that an exec from one to the other succeeded, from
/// their executables and names, while an exec that leaves everything as it was failed.
#[test]
fn exec_succeeds_into_a_program_with_the_same_layout() {
    let sleep = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("sleep"))
        .find(|path| path.exists())
        .expect("sleep should be in PATH");
    let dir = tempfile::tempdir().unwrap();
    let [first, second] = ["aaaa", "bbbb"].map(|name| {
        let path = dir.path().join(name);
        fs::copy(&sleep, &path).unwrap();
        sleep_without_randomization(&path)
    });

    let before = ExecMarks::read(first.id() as libc::pid_t, first.id() as libc::pid_t);
    let after = ExecMarks::read(second.id() as libc::pid_t, second.id() as libc::pid_t);
    for mut child in [first, second] {
        let _ = child.kill();
        let _ = child.wait();
    }
    assert!(before.layout.is_some(), "{before:?}");
    assert_eq!(before.layout, after.layout, "the layouts differ");

    let exec = Exec {
        tid: 1,
        pidfd: None,
        marks: before,
    };
    assert_eq!(
        exec.end(&after),
        ExecEnd::Succeeded,
        "{:?} and {after:?}",
        exec.marks
    );
    assert_eq!(exec.end(&exec.marks), ExecEnd::Failed, "{:?}", exec.marks);
}

/// An exec from a thread other than the main thread ends when that thread exits, which it does
/// when the exec succeeds, even when the supervisor has no pidfd of the thread.
#[test]
fn exec_without_a_pidfd_ends_when_its_thread_exits() {
    let tgid = std::process::id() as libc::pid_t;
    let (tid_tx, tid_rx) = mpsc::channel();
    let (exit_tx, exit_rx) = mpsc::channel::<()>();
    let thread = thread::spawn(move || {
        tid_tx.send(nix::unistd::gettid().as_raw()).unwrap();
        let _ = exit_rx.recv();
    });
    let exec = Exec {
        tid: tid_rx.recv().unwrap(),
        pidfd: None,
        marks: ExecMarks::default(),
    };

    assert_eq!(
        exec.outcome(tgid, tgid),
        None,
        "the exec ended while its thread runs"
    );
    exit_tx.send(()).unwrap();
    thread.join().unwrap();
    // The kernel removes the thread from `/proc` shortly after the join.
    wait_until("the exec ends after its thread exited", || {
        exec.outcome(tgid, tgid).is_some()
    });
}

/// An exec of the main thread ends at a trapped syscall of another thread once the process runs
/// the new program, even while the main thread makes no trapped syscall.
#[test]
fn exec_of_the_main_thread_ends_when_the_new_program_runs() {
    let mut sh = resolve_command("sh")
        .args(["-c", "read line; exec sleep 30"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = sh.id() as libc::pid_t;
    let exec = Exec {
        tid: pid,
        pidfd: None,
        marks: ExecMarks::read(pid, pid),
    };
    // The tid of another thread of the process, which the supervisor doesn't know.
    let other_thread = pid + 1;

    assert_eq!(
        exec.outcome(pid, other_thread),
        None,
        "the exec ended before the process executed the program"
    );
    sh.stdin.take().unwrap().write_all(b"\n").unwrap();
    wait_until("the exec ends once `sleep` runs", || {
        exec.outcome(pid, other_thread).is_some()
    });
    let outcome = exec.outcome(pid, other_thread);
    let _ = sh.kill();
    let _ = sh.wait();
    assert_eq!(outcome, Some(ExecEnd::Succeeded));
}

/// The marks of a process whose main thread has exited, while another thread keeps running, hold
/// the layout and the executable, which the kernel shows only for the process's live threads. So
/// an exec of the other thread that succeeds into the same executable, under the same name, is
/// seen.
#[test]
fn marks_survive_the_exit_of_the_main_thread() {
    // SAFETY: nextest runs each test in a process of its own, whose other thread, libtest's main
    // thread, only waits for the test, without holding a lock, so the child may start a thread.
    let pid = match unsafe { fork() }.unwrap() {
        ForkResult::Parent { child } => child.as_raw(),
        ForkResult::Child => {
            thread::spawn(|| {
                loop {
                    pause();
                }
            });
            // Ends the main thread alone, like `pthread_exit`.
            unsafe { libc::syscall(libc::SYS_exit, 0) };
            unreachable!("the main thread exited");
        }
    };
    // Kills and reaps the child, with all its threads, when the test ends.
    let _child = mem::DropGuard::new(pid, |pid| {
        let _ = kill(Pid::from_raw(pid), Signal::SIGKILL);
        let _ = waitpid(Pid::from_raw(pid), None);
    });

    let mut other_thread = None;
    wait_until("the main thread exits while the other thread runs", || {
        let main_thread_exited = Stat::from_file(format!("/proc/{pid}/task/{pid}/stat"))
            .is_ok_and(|stat| stat.state == 'Z');
        other_thread = fs::read_dir(format!("/proc/{pid}/task"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|task| task.file_name().to_str()?.parse::<libc::pid_t>().ok())
            .find(|&tid| tid != pid);
        main_thread_exited && other_thread.is_some()
    });
    let other_thread = other_thread.unwrap();

    let marks = ExecMarks::read(pid, other_thread);
    assert!(
        marks.layout.is_some(),
        "the marks should hold the layout: {marks:?}"
    );
    assert!(
        marks.executable.is_some(),
        "the marks should hold the executable: {marks:?}"
    );
}

/// Waits until `condition` holds, for at most 10 seconds.
fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        thread::sleep(Duration::from_millis(10));
    }
}
