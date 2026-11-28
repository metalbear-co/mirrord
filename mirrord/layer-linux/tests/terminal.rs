#![cfg(target_os = "linux")]
#![allow(clippy::indexing_slicing)]
//! Tests of job control from a real terminal under the seccomp layer.
//!
//! An interactive `bash` runs in its own session, with a pseudo-terminal as its controlling
//! terminal, and starts `mirrord layer-linux wrapper -- <command>` as a foreground job. The tests
//! type `^C`, `^Z`, `fg`, `^\` and commands, and check what the program and the shell report and
//! the states of the processes in `/proc`.

mod common;

use std::{
    fmt,
    fs::File,
    io::{Read, Write},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::process::CommandExt,
    },
    path::Path,
    process::{Child, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use common::*;
use core::assert_matches;
use mirrord_command::resolve_command;
use mirrord_config::{LayerConfig, MIRRORD_LAYER_INTPROXY_ADDR};
use nix::{
    fcntl::{OFlag, open},
    pty::{grantpt, posix_openpt, ptsname_r, unlockpt},
    sys::{
        signal::{Signal, kill},
        stat::Mode,
    },
    unistd::{Pid, getpgid, setsid},
};
use procfs::process::Process;

/// How long a test waits for an expected output on the terminal or an expected state of a process.
const TERMINAL_TIMEOUT: Duration = Duration::from_secs(20);

/// The shell's prompt, which marks the end of each command's output.
const PROMPT: &str = "PROMPT> ";

nix::ioctl_write_ptr_bad!(
    /// `TIOCSWINSZ`, which sets the size of a terminal.
    set_window_size,
    libc::TIOCSWINSZ,
    libc::winsize
);

nix::ioctl_write_int_bad!(
    /// `TIOCSCTTY`, which makes a terminal the controlling terminal of the caller's session.
    set_controlling_terminal,
    libc::TIOCSCTTY
);

nix::ioctl_write_int_bad!(
    /// `TIOCSIG`, which sends a signal to the foreground process group of a pseudo-terminal, as
    /// the terminal's special characters do.
    send_terminal_signal,
    libc::TIOCSIG
);

/// An interactive `bash` in a pseudo-terminal, in its own session, with job control. Its `Display`
/// shows the terminal's output, for the messages of the checks that fail.
struct Terminal {
    /// The shell's working directory, removed with the terminal.
    _dir: tempfile::TempDir,

    /// The master end of the pseudo-terminal, which the test types into.
    master: File,

    shell: Child,

    /// The chunks of the terminal's output, which a thread reads until no process has the
    /// terminal's slave end open anymore, or until the terminal is dropped.
    output_rx: mpsc::Receiver<Vec<u8>>,

    /// Everything that the terminal has printed so far.
    output: Vec<u8>,

    /// The position in the output up to which the expectations have matched.
    matched: usize,

    /// The intproxy of the wrappers that the shell runs.
    _intproxy: SessionIntproxy,
}

/// Opens a pseudo-terminal and returns its master and slave ends.
fn open_pty() -> (OwnedFd, OwnedFd) {
    let flags = OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC;
    let master = posix_openpt(flags).expect("posix_openpt");
    grantpt(&master).expect("grantpt");
    unlockpt(&master).expect("unlockpt");
    let name = ptsname_r(&master).expect("ptsname_r");
    let slave =
        open(name.as_str(), flags, Mode::empty()).expect("open the pseudo-terminal's slave");

    let size = libc::winsize {
        ws_row: 50,
        ws_col: 250,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // The size only makes the output easier to read, so a failure doesn't matter.
    let _ = unsafe { set_window_size(master.as_raw_fd(), &size) };

    (master.into(), slave)
}

impl Terminal {
    /// Starts `bash --norc --noprofile --noediting -i`, and waits for its prompt.
    fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (master, slave) = open_pty();
        let intproxy = SessionIntproxy::start();

        let mut bash = resolve_command("bash");
        bash.args(["--norc", "--noprofile", "--noediting", "-i"])
            .current_dir(dir.path())
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave))
            .env("PS1", PROMPT)
            .env("TERM", "dumb")
            .env("LC_ALL", "C")
            .env("HISTFILE", "/dev/null")
            .env(MIRRORD_LAYER_INTPROXY_ADDR, intproxy.address().to_string())
            .env(LayerConfig::RESOLVED_CONFIG_ENV, config().encode().unwrap())
            .env_remove("PROMPT_COMMAND")
            .env_remove("BASH_ENV")
            .env_remove("ENV");
        // SAFETY: the hook only makes async-signal-safe calls. The stdio is set up when it runs.
        unsafe {
            bash.pre_exec(|| {
                setsid()?;
                set_controlling_terminal(0, 0)?;
                Ok(())
            });
        }
        let shell = bash.spawn().expect("start bash");

        let master = File::from(master);
        let (output_tx, output_rx) = mpsc::channel();
        let mut reader = master.try_clone().unwrap();
        // Nothing joins the thread, because when a test fails, a process may still have the slave
        // end open, which keeps the thread's read from returning.
        thread::spawn(move || {
            let mut buffer = [0u8; 4096];
            // The read fails with `EIO` once no process has the slave end open.
            while let Ok(read @ 1..) = reader.read(&mut buffer) {
                if output_tx.send(buffer[..read].to_vec()).is_err() {
                    break;
                }
            }
        });

        let mut terminal = Self {
            _dir: dir,
            master,
            shell,
            output_rx,
            output: Vec::new(),
            matched: 0,
            _intproxy: intproxy,
        };
        terminal.expect_prompt();

        terminal
    }

    fn shell_pid(&self) -> Pid {
        Pid::from_raw(self.shell.id() as libc::pid_t)
    }

    /// Types the text, like `"\x03"` for `^C`.
    fn send(&mut self, text: &str) {
        self.master
            .write_all(text.as_bytes())
            .expect("write to the pseudo-terminal");
    }

    fn send_line(&mut self, line: &str) {
        self.send(&format!("{line}\n"));
    }

    /// Waits until `needle` shows up after the previous match, and returns the output before it.
    fn expect(&mut self, needle: &str) -> String {
        let deadline = Instant::now() + TERMINAL_TIMEOUT;
        loop {
            if let Some(found) = self.output[self.matched..]
                .windows(needle.len())
                .position(|window| window == needle.as_bytes())
            {
                let before =
                    String::from_utf8_lossy(&self.output[self.matched..self.matched + found])
                        .replace('\r', "");
                self.matched += found + needle.len();
                return before;
            }

            let chunk = self
                .output_rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()));
            match chunk {
                Ok(chunk) => self.output.extend(chunk),
                Err(_) => panic!(
                    "timed out after {TERMINAL_TIMEOUT:?} waiting for {needle:?} on the \
                     terminal\n{self}"
                ),
            }
        }
    }

    fn expect_prompt(&mut self) -> String {
        self.expect(PROMPT)
    }

    /// Waits for the `READY pid=<pid> child=<pid>` line of the `terminal-job` program.
    fn expect_ready(&mut self) -> (Pid, Pid) {
        self.expect("READY pid=");
        let line = self.expect("\n");
        let mut fields = line.trim().split(" child=");
        let pid = fields
            .next()
            .and_then(|pid| pid.parse().ok().map(Pid::from_raw));
        let child = fields
            .next()
            .and_then(|pid| pid.parse().ok().map(Pid::from_raw));
        match (pid, child) {
            (Some(pid), Some(child)) => (pid, child),
            _ => panic!("can't parse the READY line {line:?}\n{self}"),
        }
    }

    /// Returns the exit status (`$?`) of the last foreground command, which the shell prints with
    /// `echo STATUS-$?`.
    fn last_status(&mut self) -> i32 {
        self.send_line("echo STATUS-$?");
        // The echo of the typed line shows `STATUS-$?`, and the output shows the number.
        loop {
            self.expect("STATUS-");
            let rest = self.expect("\n");
            if let Ok(status) = rest.trim().parse() {
                self.expect_prompt();
                return status;
            }
        }
    }

    /// Waits until `check` holds for the state of the process, and fails the test with `what` and
    /// `expected` if it doesn't.
    fn wait_state(
        &self,
        what: &str,
        pid: Pid,
        check: impl Fn(Option<char>) -> bool,
        expected: &str,
    ) {
        let reached = wait_until(TERMINAL_TIMEOUT, || check(state(pid)).then_some(()));
        assert!(
            reached.is_some(),
            "{what} (pid {pid}) is in the state {:?}, which should be {expected}\n{self}",
            state(pid)
        );
    }

    /// The pids of the wrapper and the supervisor that run `program`, which the shell started.
    fn layer_pids(&self, program: Pid) -> (Pid, Pid) {
        let parent = |pid: Pid| {
            let stat = Process::new(pid.as_raw()).ok()?.stat().ok()?;
            Some(Pid::from_raw(stat.ppid))
        };
        let supervisor = parent(program).unwrap_or_else(|| panic!("the program is gone\n{self}"));
        let wrapper =
            parent(supervisor).unwrap_or_else(|| panic!("the supervisor is gone\n{self}"));
        assert_eq!(
            parent(wrapper),
            Some(self.shell_pid()),
            "the processes should be bash ({}) -> wrapper ({wrapper}) -> supervisor \
             ({supervisor}) -> program ({program})\n{self}",
            self.shell_pid()
        );

        (wrapper, supervisor)
    }

    /// Exits the shell, and fails the test if the shell doesn't exit.
    fn finish(mut self) {
        self.send_line("exit");
        let exited = wait_until(TERMINAL_TIMEOUT, || self.shell.try_wait().unwrap());
        assert!(exited.is_some(), "bash didn't exit\n{self}");
    }
}

impl fmt::Display for Terminal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "=== the terminal's output, matched up to byte {}:\n{}\n=== end of the output",
            self.matched,
            String::from_utf8_lossy(&self.output).replace('\r', "")
        )
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        kill_tree(self.shell_pid());
        let _ = self.shell.wait();
    }
}

/// Quotes the path for the shell.
fn shell_quote(path: &Path) -> String {
    let path = path.to_str().expect("a UTF-8 path");
    assert!(
        !path.contains('\''),
        "the path shouldn't contain a quote: {path}"
    );

    format!("'{path}'")
}

/// The command line that runs the `terminal-job` program with `arg`, with or without the layer.
fn job_command(with_layer: bool, arg: &str) -> String {
    let program = shell_quote(&app("lifecycle", "terminal-job", Flavor::Glibc));
    if with_layer {
        format!(
            "{} layer-linux wrapper -- {program} {arg}",
            shell_quote(&cli())
        )
    } else {
        format!("{program} {arg}")
    }
}

/// `^C` reaches the program exactly once, because the wrapper doesn't forward the terminal's
/// signals. `^Z` stops the wrapper, the program and its child, but not the supervisor. `fg`
/// resumes them, and the supervisor still serves the program's trapped syscalls.
#[test]
fn ctrl_c_ctrl_z_fg() {
    let mut terminal = Terminal::start();
    terminal.send_line(&job_command(true, ""));
    let (program, child) = terminal.expect_ready();
    let (wrapper, supervisor) = terminal.layer_pids(program);

    terminal.send_line("stat");
    terminal.expect("STAT ok");

    terminal.send("\x03");
    terminal.expect("SIGNAL int=1 term=0");
    terminal.send_line("count");
    terminal.expect("COUNT int=1 term=0");

    terminal.send("\x1a");
    terminal.expect("Stopped");
    terminal.expect_prompt();
    let stopped = |state: Option<char>| state == Some('T');
    terminal.wait_state("the wrapper", wrapper, stopped, "T (stopped)");
    terminal.wait_state("the program", program, stopped, "T (stopped)");
    terminal.wait_state("the program's child", child, stopped, "T (stopped)");
    assert_matches!(
        state(supervisor),
        Some(state) if state != 'T' && state != 't',
        "the supervisor (pid {supervisor}) should run, and not be stopped\n{terminal}"
    );

    terminal.send_line("fg");
    let running = |state: Option<char>| matches!(state, Some('S' | 'R'));
    terminal.wait_state("the wrapper", wrapper, running, "S or R (resumed)");
    terminal.wait_state("the program", program, running, "S or R (resumed)");
    terminal.wait_state("the program's child", child, running, "S or R (resumed)");
    terminal.send_line("stat");
    terminal.expect("STAT ok");
    // The program has still received a single `SIGINT`, even after the job control signals.
    terminal.send_line("count");
    terminal.expect("COUNT int=1 term=0");

    terminal.send_line("quit");
    terminal.expect_prompt();
    let status = terminal.last_status();
    assert_eq!(status, 0, "the $? after quit\n{terminal}");
    terminal.finish();
}

/// `^\` kills the program with `SIGQUIT`, and bash reports it as it does without the layer. The
/// program disables its core dumps, so that bash reports `Quit` with and without the layer. The
/// wrapper kills itself without dumping core, so with the layer bash never reports
/// `Quit (core dumped)`.
#[test]
fn ctrl_backslash_reports_as_without_layer() {
    let mut terminal = Terminal::start();
    let mut quit = |with_layer| {
        let command = job_command(with_layer, "--no-core");
        terminal.send_line(&command);
        terminal.expect_ready();
        terminal.send("\x1c");
        let output = terminal.expect_prompt();
        // The report leaves out the command line, which bash repeats after the reason.
        let report = output
            .lines()
            .find(|line| line.contains("Quit"))
            .unwrap_or_else(|| {
                panic!("bash didn't report the SIGQUIT, its output: {output:?}\n{terminal}")
            })
            .replace(&command, "")
            .trim()
            .to_owned();
        (report, terminal.last_status())
    };
    let without_layer = quit(false);
    let with_layer = quit(true);
    assert_eq!(
        with_layer, without_layer,
        "bash should report the program's death with the layer as without it\n{terminal}"
    );
    assert_eq!(
        with_layer.1,
        128 + libc::SIGQUIT,
        "the $? of the program that SIGQUIT killed\n{terminal}"
    );
    terminal.finish();
}

/// A program under the layer reads what the user types in the terminal.
#[test]
fn reads_from_terminal() {
    let mut terminal = Terminal::start();
    terminal.send_line(&format!(
        "{} layer-linux wrapper -- head -n1",
        shell_quote(&cli())
    ));

    // The test types only once `head` waits for input, so that bash doesn't read the line.
    let head = wait_until(TERMINAL_TIMEOUT, || {
        descendants(terminal.shell_pid()).into_iter().find(|&pid| {
            Process::new(pid.as_raw())
                .and_then(|process| process.stat())
                .is_ok_and(|stat| stat.comm == "head" && stat.state == 'S')
        })
    });
    assert!(
        head.is_some(),
        "`head` didn't start and wait for the terminal\n{terminal}"
    );

    terminal.send_line("typed-input-42");
    // The terminal echoes the line, and then `head` prints it.
    terminal.expect("typed-input-42");
    terminal.expect("typed-input-42");
    terminal.expect_prompt();
    let status = terminal.last_status();
    assert_eq!(status, 0, "the $? after head\n{terminal}");
    terminal.finish();
}

/// `kill -TERM <wrapper>` from outside the job reaches the program once.
#[test]
fn sigterm_to_wrapper_reaches_program_once() {
    let mut terminal = Terminal::start();
    terminal.send_line(&job_command(true, ""));
    let (program, _) = terminal.expect_ready();
    let (wrapper, _) = terminal.layer_pids(program);

    if let Err(error) = kill(wrapper, Signal::SIGTERM) {
        panic!("kill: {error}\n{terminal}");
    }
    terminal.expect("SIGNAL int=0 term=1");
    terminal.send_line("stat");
    terminal.expect("STAT ok");
    terminal.send_line("count");
    terminal.expect("COUNT int=0 term=1");

    terminal.send_line("quit");
    terminal.expect_prompt();
    let status = terminal.last_status();
    assert_eq!(status, 0, "the $? after quit\n{terminal}");
    terminal.finish();
}

/// A `^C` that the terminal sends while the program starts reaches the program. This holds even
/// when the `^C` comes before the program has joined the job, and the wrapper reads the `^C` only
/// after the supervisor has reported the program's start.
///
/// The wrapper runs in a session of its own, with the pseudo-terminal as its controlling terminal.
/// The test stops the wrapper as soon as the wrapper has started the supervisor, and types `^C`,
/// which then reaches only the wrapper. Once the program has joined the job, the test continues the
/// wrapper, so that the wrapper reads the start and the `^C` together.
#[test]
fn ctrl_c_during_startup_reaches_the_program() {
    let (master, slave) = open_pty();
    let dir = RunDir::new();
    let mut command = wrapper(["sleep", "30"]);
    command
        .current_dir(dir.path())
        .stdin(Stdio::null())
        .stdout(File::create(dir.path().join("stdout")).unwrap())
        .stderr(File::create(dir.path().join("stderr")).unwrap());
    // The test keeps the slave open: the kernel disassociates a terminal whose slave is closed
    // from its session.
    let slave_fd = slave.as_raw_fd();
    // SAFETY: the hook only makes async-signal-safe calls.
    unsafe {
        command.pre_exec(move || {
            setsid()?;
            set_controlling_terminal(slave_fd, 0)?;
            Ok(())
        });
    }
    let running = dir.start(command);
    let wrapper = running.pid;

    // The loop spins rather than polling with `wait_until`, whose interval would often miss the
    // startup.
    let deadline = Instant::now() + TERMINAL_TIMEOUT;
    while children(wrapper).next().is_none() && Instant::now() < deadline {
        thread::yield_now();
    }
    kill(wrapper, Signal::SIGSTOP).expect("stop the wrapper");
    unsafe { send_terminal_signal(master.as_raw_fd(), libc::SIGINT) }.expect("type ^C");
    wait_until(TERMINAL_TIMEOUT, || {
        descendants(wrapper)
            .into_iter()
            .any(|pid| getpgid(Some(pid)) == Ok(wrapper))
            .then_some(())
    })
    .expect("the program didn't join the job");
    // The supervisor reports the start right after the program has joined the job. Nothing shows
    // that it did, and when the wrapper reads the start alone, the test passes anyway.
    thread::sleep(Duration::from_millis(100));
    kill(wrapper, Signal::SIGCONT).expect("continue the wrapper");

    running
        .timeout(TERMINAL_TIMEOUT)
        .wait()
        .expect_signal(Signal::SIGINT);
}
