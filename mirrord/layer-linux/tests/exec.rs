#![cfg(target_os = "linux")]
//! `mirrord exec` with `experimental.seccomp_layer`, which runs the program under the seccomp layer
//! rather than under the `LD_PRELOAD` layer.
//!
//! The tests give the CLI its configuration file on stdin, with `--config-file -`.

mod common;

use std::{
    fs,
    io::{self, Read, Write},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
    process::{Child, Command, Output, Stdio},
    sync::{Arc, Condvar, Mutex, mpsc},
    thread,
    time::Duration,
};

use common::*;
use mirrord_command::resolve_command;
use mirrord_config::MIRRORD_TEST_INTPROXY_ADDR;
use mirrord_layer_tests::TestIntProxy;
use nix::{
    errno::Errno,
    sys::{
        prctl::set_no_new_privs,
        signal::{Signal, kill},
    },
    unistd::Pid,
};
use rstest::rstest;

/// The configuration that turns on the seccomp layer, and nothing else.
const SECCOMP_LAYER: &str = r#"{"experimental": {"seccomp_layer": true}}"#;

/// Runs `mirrord exec` with the seccomp layer, against `intproxy` rather than an agent.
fn exec(intproxy: &SessionIntproxy, command: &[&str]) -> Output {
    run_mirrord(
        intproxy.address(),
        "off",
        &["exec"],
        SECCOMP_LAYER,
        command,
        &[],
    )
}

/// Starts `command`, which reads its configuration file from stdin, and writes `config` to its
/// stdin. The stdout and the stderr are pipes, for [`Child::wait_with_output`].
fn spawn_with_config(command: &mut Command, config: &str) -> Child {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The stdin is dropped at the end of the statement, which closes the pipe, so that the CLI
    // reads the end of the configuration.
    child
        .stdin
        .take()
        .unwrap()
        .write_all(config.as_bytes())
        .unwrap();

    child
}

/// Runs `mirrord <subcommand>` with `config` as the JSON of its configuration file, with
/// `progress` as its progress mode, and with `envs` added to its environment, against the intproxy
/// at `intproxy` rather than an agent. The run gets a temporary directory of its own as its
/// `TMPDIR`, unless `envs` sets it.
fn run_mirrord(
    intproxy: SocketAddr,
    progress: &str,
    subcommand: &[&str],
    config: &str,
    command: &[&str],
    envs: &[(&str, &std::ffi::OsStr)],
) -> Output {
    let dir = tempfile::tempdir().unwrap();
    let mut mirrord = resolve_command(cli());
    mirrord
        .args(subcommand)
        .args(["--config-file", "-", "--"])
        .args(command)
        .env("MIRRORD_IMPERSONATED_TARGET", "pod/mock-target")
        .env(MIRRORD_TEST_INTPROXY_ADDR, intproxy.to_string())
        .env("MIRRORD_PROGRESS_MODE", progress)
        .env("TMPDIR", dir.path())
        .envs(envs.iter().copied());

    let output = spawn_with_config(&mut mirrord, config)
        .wait_with_output()
        .unwrap();
    println!("{output:?}");
    output
}

/// `exec` runs the program under the seccomp layer, even when the program is static and
/// `LD_PRELOAD` can't load a library into it. The program prints its hostname, which is the remote
/// one only under the layer.
#[rstest]
fn exec_runs_the_program_under_the_layer(
    #[values(Flavor::Glibc, Flavor::Musl, Flavor::Go)] flavor: Flavor,
) {
    let intproxy = SessionIntproxy::start();
    let program = app("basic", "hostname", flavor);

    let output = exec(&intproxy, &[program.to_str().unwrap()]);
    assert!(output.status.success());
    assert_eq!(output.stdout, TestIntProxy::REMOTE_HOSTNAME);
}

/// `exec` doesn't load the `LD_PRELOAD` layer into the program on top of the seccomp layer.
#[test]
fn exec_sets_no_preload() {
    let intproxy = SessionIntproxy::start();
    let output = exec(&intproxy, &["sh", "-c", "echo ${LD_PRELOAD-unset}"]);
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "unset");
}

/// Without `--executable`, the program is the executable that the command's `argv[0]` names in
/// `PATH`, even when the wrapper inherited `MIRRORD_LAYER_LINUX_HANDOVER`, the variable in which
/// the wrapper hands the executable over to the supervisor, for example from a container image.
#[test]
fn inherited_handover_is_ignored() {
    let dir = RunDir::new();
    let mut command = dir.command(["true"]);
    command.env(
        "MIRRORD_LAYER_LINUX_HANDOVER",
        r#"{"executable": {"Unix": [47, 110, 111, 110, 101]}}"#,
    );
    dir.run(command).expect_code(0);
}

/// An inherited `MIRRORD_SECCOMP_LAYER_EXEC_ERRNO_FD` that names the program's stdout, which a
/// target's environment may hold, leaves the stdout alone, because the wrapper takes `ci start`'s
/// pipe only from its own `--exec-errno-fd`.
#[test]
fn inherited_exec_errno_variable_leaves_stdout_alone() {
    let intproxy = SessionIntproxy::start();
    let output = run_mirrord(
        intproxy.address(),
        "off",
        &["exec"],
        SECCOMP_LAYER,
        &["echo", "hello"],
        &[("MIRRORD_SECCOMP_LAYER_EXEC_ERRNO_FD", "1".as_ref())],
    );
    assert!(output.status.success());
    assert_eq!(output.stdout, b"hello\n");
}

/// The program gets the `argv[0]` that the user typed, as without mirrord, rather than the path
/// of its executable, which `exec` looks up and runs.
#[test]
fn exec_keeps_argv0() {
    let intproxy = SessionIntproxy::start();
    let output = exec(
        &intproxy,
        &["sh", "-c", r#"tr '\0' '\n' < /proc/$$/cmdline | head -n 1"#],
    );
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout), "sh\n");
}

/// A relay of TCP connections to an intproxy. It holds back what the intproxy sends on every
/// connection until [`Self::release`], so that a test can act while the supervisor waits for the
/// program's session.
struct HeldRelay {
    address: SocketAddr,

    /// The channel on which the relay tells the test that a client has sent its first bytes.
    request_rx: mpsc::Receiver<()>,

    /// Whether the relay forwards what the intproxy sends. The relay's threads wait on the
    /// condition variable until it's `true`.
    released: Arc<(Mutex<bool>, Condvar)>,
}

impl HeldRelay {
    fn start(intproxy: SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (request_tx, request_rx) = mpsc::channel();
        let released = Arc::new((Mutex::new(false), Condvar::new()));

        let held = released.clone();
        thread::spawn(move || {
            for client in listener.incoming() {
                let mut client = client.unwrap();
                let mut server = TcpStream::connect(intproxy).unwrap();
                let (mut client_reader, mut server_writer) =
                    (client.try_clone().unwrap(), server.try_clone().unwrap());
                let request_tx = request_tx.clone();
                thread::spawn(move || {
                    let mut buffer = [0; 4096];
                    while let Ok(read @ 1..) = client_reader.read(&mut buffer) {
                        let _ = request_tx.send(());
                        let bytes = buffer.get(..read).unwrap_or_default();
                        if server_writer.write_all(bytes).is_err() {
                            break;
                        }
                    }
                    let _ = server_writer.shutdown(Shutdown::Write);
                });
                let held = held.clone();
                thread::spawn(move || {
                    let (lock, condvar) = held.as_ref();
                    let _released = condvar.wait_while(lock.lock().unwrap(), |released| !*released);
                    let _ = io::copy(&mut server, &mut client);
                    let _ = client.shutdown(Shutdown::Write);
                });
            }
        });

        Self {
            address,
            request_rx,
            released,
        }
    }

    /// Waits until a client has sent something.
    fn wait_for_request(&self) {
        self.request_rx
            .recv_timeout(Duration::from_secs(20))
            .expect("nothing connected to the intproxy");
    }

    /// Makes the relay forward what the intproxy sends from now on.
    fn release(&self) {
        let (lock, condvar) = self.released.as_ref();
        *lock.lock().unwrap() = true;
        condvar.notify_all();
    }
}

/// `Ready!` comes before the program's output even when the wrapper, which prints `Ready!`, is
/// slow, because the program runs only after the wrapper has printed it. The test stops the wrapper
/// from the request of the program's session until the program has had time to run.
#[test]
fn exec_is_ready_before_the_program_runs() {
    let intproxy = SessionIntproxy::start();
    let relay = HeldRelay::start(intproxy.address());
    let dir = tempfile::tempdir().unwrap();
    let mut mirrord = resolve_command(cli());
    mirrord
        .args(["exec", "--config-file", "-", "--", "echo", "ran"])
        .env("MIRRORD_IMPERSONATED_TARGET", "pod/mock-target")
        .env(MIRRORD_TEST_INTPROXY_ADDR, relay.address.to_string())
        .env("MIRRORD_PROGRESS_MODE", "simple")
        .env("TMPDIR", dir.path());
    let mirrord = spawn_with_config(&mut mirrord, SECCOMP_LAYER);
    // `exec` executes the wrapper in its own place.
    let wrapper = Pid::from_raw(mirrord.id() as libc::pid_t);

    relay.wait_for_request();
    kill(wrapper, Signal::SIGSTOP).expect("stop the wrapper");
    relay.release();
    thread::sleep(Duration::from_millis(500));
    kill(wrapper, Signal::SIGCONT).expect("continue the wrapper");

    let output = mirrord.wait_with_output().unwrap();
    println!("{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success());
    assert!(stdout.ends_with("Ready!\nran\n"), "{stdout}");
}

/// `mirrord ci start` runs the program under the layer too, even when it spawns the program
/// rather than becoming it, which it does when the program's output goes to files. The program
/// prints its hostname, which is the remote one only under the layer.
#[test]
fn ci_start_runs_the_program_under_the_layer() {
    let intproxy = SessionIntproxy::start();
    let output_dir = tempfile::tempdir().unwrap();
    let program = app("basic", "hostname", Flavor::Musl);

    let config = format!(
        r#"{{"experimental": {{"seccomp_layer": true}}, "ci": {{"output_dir": "{}"}}}}"#,
        output_dir.path().display()
    );
    let output = run_mirrord(
        intproxy.address(),
        "off",
        &["ci", "start", "--foreground"],
        &config,
        &[program.to_str().unwrap()],
        &[],
    );
    assert!(output.status.success());

    // `ci start` writes the program's output to files in a directory of its own.
    let run = fs::read_dir(output_dir.path())
        .unwrap()
        .next()
        .expect("ci start made a directory for the run")
        .unwrap()
        .path();
    assert_eq!(
        fs::read(run.join("stdout")).unwrap(),
        TestIntProxy::REMOTE_HOSTNAME
    );
}

/// `mirrord ci start` fails when the program can't be executed, as it does when it spawns the
/// program itself rather than the layer's wrapper, both with the program in the foreground and in
/// the background. Here the program is a script whose interpreter doesn't exist.
#[rstest]
#[case::foreground(&["ci", "start", "--foreground"])]
#[case::background(&["ci", "start"])]
fn ci_start_fails_when_the_program_cant_be_executed(#[case] subcommand: &[&str]) {
    let intproxy = SessionIntproxy::start();
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("script");
    fs::write(&script, "#!/nonexistent/interpreter\n").unwrap();
    fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();

    assert_ci_start_fails(intproxy.address(), subcommand, script.to_str().unwrap());
}

/// `mirrord ci start` fails when the layer fails before it executes the program, rather than
/// report the wrapper as the running program, both with the program in the foreground and in the
/// background. Here the wrapper can't connect to the intproxy, because nothing listens at its
/// address.
#[rstest]
#[case::foreground(&["ci", "start", "--foreground"])]
#[case::background(&["ci", "start"])]
fn ci_start_fails_when_the_layer_fails(#[case] subcommand: &[&str]) {
    let closed = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    assert_ci_start_fails(closed, subcommand, "true");
}

/// Runs `mirrord <subcommand>` with `program` under the seccomp layer, against the intproxy at
/// `intproxy`, and checks that it fails, and that it leaves no process group in its state for
/// `mirrord ci stop` to signal later.
fn assert_ci_start_fails(intproxy: SocketAddr, subcommand: &[&str], program: &str) {
    let dir = tempfile::tempdir().unwrap();
    let config = format!(
        r#"{{"experimental": {{"seccomp_layer": true}}, "ci": {{"output_dir": "{}"}}}}"#,
        dir.path().display()
    );
    let output = run_mirrord(
        intproxy,
        "off",
        subcommand,
        &config,
        &[program],
        &[("TMPDIR", dir.path().as_os_str())],
    );
    assert!(!output.status.success(), "ci start should fail");
    assert!(String::from_utf8_lossy(&output.stderr).contains("Failed to execute binary"));

    // The state is in the CLI's `TMPDIR`. A foreground run writes none.
    if let Ok(state) = fs::read(dir.path().join("mirrord/mirrord-for-ci.json")) {
        let state: serde_json::Value = serde_json::from_slice(&state).unwrap();
        assert_eq!(
            state.get("user_process_groups"),
            Some(&serde_json::json!([])),
            "the state should record no process group"
        );
    }
}

/// The program doesn't get the inherited variables that `feature.env.unset` names, whatever the
/// case of their names, while the CLI still has them. This holds both when the CLI becomes the
/// wrapper (`exec`) and when it spawns the wrapper (`ci start` with the output in files).
#[rstest]
#[case::exec(&["exec"])]
#[case::ci_start_spawning(&["ci", "start", "--foreground"])]
fn program_doesnt_get_the_unset_variables(#[case] subcommand: &[&str]) {
    let intproxy = SessionIntproxy::start();
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("profile");

    let config = format!(
        r#"{{"experimental": {{"seccomp_layer": true}}, "feature": {{"env": {{"unset": ["AWS_PROFILE"]}}}}, "ci": {{"output_dir": "{}"}}}}"#,
        dir.path().display()
    );
    let script = format!("echo ${{aws_profile-unset}} > {}", profile.display());
    let output = run_mirrord(
        intproxy.address(),
        "off",
        subcommand,
        &config,
        &["sh", "-c", &script],
        &[("aws_profile", std::ffi::OsStr::new("production"))],
    );
    assert!(output.status.success());

    assert_eq!(fs::read_to_string(&profile).unwrap(), "unset\n");
}

/// An `LD_PRELOAD` value that names a library that doesn't exist. The dynamic loader of each
/// dynamically linked process that starts with it prints an error on stderr, and continues.
const MISSING_LIBRARY: &str = "/nonexistent/libmissing.so";

/// Checks, from the loaders' errors in `stderr`, that the CLI that the test runs is the only
/// process that loaded with [`MISSING_LIBRARY`], and that the static program, which ignores the
/// variable, still got it in its `environ`.
fn assert_only_the_cli_loaded_with_preload(stderr: &[u8], environ: &[u8]) {
    let stderr = String::from_utf8_lossy(stderr);
    assert_eq!(
        stderr.matches(MISSING_LIBRARY).count(),
        1,
        "only the CLI that the test runs should load with LD_PRELOAD: {stderr}"
    );

    let preload = format!("LD_PRELOAD={MISSING_LIBRARY}");
    assert!(
        environ
            .split(|&byte| byte == 0)
            .any(|variable| variable == preload.as_bytes()),
        "the program should get LD_PRELOAD: {}",
        String::from_utf8_lossy(environ)
    );
}

/// The program gets the variables of the dynamic loader, but the wrapper and the supervisor, which
/// run the dynamically linked CLI, don't load with them. This holds both when the CLI becomes the
/// wrapper (`exec`) and when it spawns the wrapper (`ci start` with the output in files).
#[rstest]
#[case::exec(&["exec"])]
#[case::ci_start_spawning(&["ci", "start", "--foreground"])]
fn program_gets_the_loader_variables(#[case] subcommand: &[&str]) {
    let intproxy = SessionIntproxy::start();
    let dir = tempfile::tempdir().unwrap();
    let app = app("basic", "cat", Flavor::Musl);

    let config = format!(
        r#"{{"experimental": {{"seccomp_layer": true}}, "ci": {{"output_dir": "{}"}}}}"#,
        dir.path().display()
    );
    let output = run_mirrord(
        intproxy.address(),
        "off",
        subcommand,
        &config,
        &[app.to_str().unwrap(), "/proc/self/environ"],
        &[("LD_PRELOAD", MISSING_LIBRARY.as_ref())],
    );
    assert!(output.status.success());

    // `ci start` writes the program's output to files in a directory of its own.
    let (environ, program_stderr) = match fs::read_dir(dir.path()).unwrap().next() {
        Some(run) => {
            let run = run.unwrap().path();
            let stdout = fs::read(run.join("stdout")).unwrap();
            (stdout, fs::read(run.join("stderr")).unwrap())
        }
        None => (output.stdout, Vec::new()),
    };
    assert_only_the_cli_loaded_with_preload(&[output.stderr, program_stderr].concat(), &environ);
}

/// `exec` says how the probe ended when the probe prints nothing. Here a seccomp filter kills the
/// probe with `SIGSYS` when it forks: glibc's `fork` makes `clone`, which the CLI doesn't make
/// before the probe, because glibc starts threads and spawns processes with `clone3`.
#[test]
fn exec_says_how_a_silent_probe_ended() {
    use std::os::unix::process::CommandExt;

    let stmt = |code: u32, k: u32| libc::sock_filter {
        code: code as u16,
        jt: 0,
        jf: 0,
        k,
    };
    // Loads the syscall's number, and kills the process that makes `clone`.
    let program = [
        stmt(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0),
        libc::sock_filter {
            code: (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16,
            jt: 0,
            jf: 1,
            k: libc::SYS_clone as u32,
        },
        stmt(libc::BPF_RET | libc::BPF_K, libc::SECCOMP_RET_KILL_PROCESS),
        stmt(libc::BPF_RET | libc::BPF_K, libc::SECCOMP_RET_ALLOW),
    ];

    let intproxy = SessionIntproxy::start();
    let mut command = resolve_command(cli());
    command
        .args(["exec", "--config-file", "-", "--", "true"])
        .env("MIRRORD_IMPERSONATED_TARGET", "pod/mock-target")
        .env(MIRRORD_TEST_INTPROXY_ADDR, intproxy.address().to_string())
        .env("MIRRORD_PROGRESS_MODE", "off");
    // SAFETY: the closure only makes syscalls, which are async-signal-safe.
    unsafe {
        command.pre_exec(move || {
            let fprog = libc::sock_fprog {
                len: program.len() as u16,
                filter: program.as_ptr().cast_mut(),
            };
            set_no_new_privs()?;
            Errno::result(libc::syscall(
                libc::SYS_seccomp,
                libc::SECCOMP_SET_MODE_FILTER,
                0,
                &raw const fprog,
            ))?;
            Ok(())
        })
    };

    let output = spawn_with_config(&mut command, SECCOMP_LAYER)
        .wait_with_output()
        .unwrap();
    println!("{output:?}");

    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("SIGSYS"),
        "exec should say how the probe ended"
    );
}

/// The probe fails, rather than waiting forever, when its child can't send it the number of the
/// listener. Here a seccomp filter makes `sendto`, the syscall behind `send`, fail.
#[test]
fn probe_fails_when_its_child_cant_report() {
    use std::{io::Read, os::unix::process::CommandExt, process::Stdio, time::Duration};

    let stmt = |code: u32, k: u32| libc::sock_filter {
        code: code as u16,
        jt: 0,
        jf: 0,
        k,
    };
    // Loads the syscall's number, and fails `sendto`, which `send` makes, with `EPERM`.
    let program = [
        stmt(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0),
        libc::sock_filter {
            code: (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16,
            jt: 0,
            jf: 1,
            k: libc::SYS_sendto as u32,
        },
        stmt(
            libc::BPF_RET | libc::BPF_K,
            libc::SECCOMP_RET_ERRNO | libc::EPERM as u32,
        ),
        stmt(libc::BPF_RET | libc::BPF_K, libc::SECCOMP_RET_ALLOW),
    ];

    let mut command = resolve_command(cli());
    command
        .args(["layer-linux", "probe"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    // SAFETY: the closure only makes syscalls, which are async-signal-safe.
    unsafe {
        command.pre_exec(move || {
            let fprog = libc::sock_fprog {
                len: program.len() as u16,
                filter: program.as_ptr().cast_mut(),
            };
            set_no_new_privs()?;
            Errno::result(libc::syscall(
                libc::SYS_seccomp,
                libc::SECCOMP_SET_MODE_FILTER,
                0,
                &raw const fprog,
            ))?;
            Ok(())
        })
    };
    let mut probe = command.spawn().unwrap();

    let status = wait_until(Duration::from_secs(20), || probe.try_wait().unwrap());
    if status.is_none() {
        probe.kill().unwrap();
        probe.wait().unwrap();
    }
    let status = status.expect("the probe didn't exit");
    let mut stderr = String::new();
    probe
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(!status.success(), "{status:?}");
    assert!(
        stderr.contains("failed to receive the child's report: the child died"),
        "{stderr}"
    );
}

/// `exec` runs the program under the layer when it inherits an ignored `SIGCHLD`, with which the
/// kernel would reap the probe before the CLI could wait for it, and the program inherits the
/// ignored `SIGCHLD`.
#[test]
fn exec_runs_with_sigchld_ignored() {
    use std::os::unix::process::CommandExt;

    use nix::sys::signal::{SigHandler, signal};

    let intproxy = SessionIntproxy::start();
    let mut command = resolve_command(cli());
    // The command has no shell, which would wait for `grep` with `SIGCHLD` ignored.
    command
        .args(["exec", "--config-file", "-", "--"])
        .args(["grep", "SigIgn", "/proc/self/status"])
        .env("MIRRORD_IMPERSONATED_TARGET", "pod/mock-target")
        .env(MIRRORD_TEST_INTPROXY_ADDR, intproxy.address().to_string())
        .env("MIRRORD_PROGRESS_MODE", "off");
    // SAFETY: the hook only makes async-signal-safe calls.
    unsafe {
        command.pre_exec(|| {
            signal(Signal::SIGCHLD, SigHandler::SigIgn)?;
            Ok(())
        });
    }

    let output = spawn_with_config(&mut command, SECCOMP_LAYER)
        .wait_with_output()
        .unwrap();
    println!("{output:?}");
    assert!(output.status.success());

    let stdout = String::from_utf8_lossy(&output.stdout);
    let ignored = stdout
        .lines()
        .find_map(|line| line.strip_prefix("SigIgn:"))
        .and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok())
        .expect("the program printed no SigIgn line");
    assert_ne!(
        ignored & 1 << (libc::SIGCHLD - 1),
        0,
        "the program should ignore SIGCHLD, and its ignored signals are {ignored:#x}"
    );
}

/// The probe passes on the machines that the tests run on, which the layer supports.
#[test]
fn probe_passes() {
    let output = resolve_command(cli())
        .args(["layer-linux", "probe"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

/// `mirrord container` refuses what it can't run under the seccomp layer before it starts
/// anything, so the test needs no container runtime. It refuses:
///
/// - the user's `--entrypoint`, because it would replace the entrypoint of the seccomp layer;
/// - a platform for the user's container or for the sidecar, in the configuration, in the user's
///   options or in `container.cli_extra_args` (`--platform`, or Podman's `--arch`, `--os` and
///   `--variant`), because the container's entrypoint, the seccomp layer's roles from the
///   sidecar's image, and the program must run on the container runtime's own CPU;
/// - an image without a command after it, because the entrypoint needs a command, and could
///   report its absence only in the container's output, which `run -d` doesn't show.
#[rstest]
#[case::entrypoint(
    SECCOMP_LAYER,
    &["docker", "run", "--entrypoint", "sh", "debian", "true"],
    "`--entrypoint`"
)]
#[case::platform(
    r#"{"experimental": {"seccomp_layer": true}, "container": {"platform": "linux/amd64"}}"#,
    &["docker", "run", "debian", "true"],
    "`container.platform`"
)]
#[case::platform_option(
    SECCOMP_LAYER,
    &["docker", "run", "--platform", "linux/amd64", "debian", "true"],
    "`--platform`"
)]
#[case::platform_option_with_its_value(
    SECCOMP_LAYER,
    &["docker", "run", "--platform=linux/amd64", "debian", "true"],
    "`--platform`"
)]
#[case::podman_arch(
    SECCOMP_LAYER,
    &["podman", "run", "--arch", "amd64", "debian", "true"],
    "`--arch`"
)]
#[case::podman_os(
    SECCOMP_LAYER,
    &["podman", "create", "--os=linux", "debian", "true"],
    "`--os`"
)]
#[case::podman_variant(
    SECCOMP_LAYER,
    &["podman", "run", "--variant", "v8", "debian", "true"],
    "`--variant`"
)]
#[case::sidecar_platform(
    r#"{"experimental": {"seccomp_layer": true}, "container": {"cli_extra_args": ["--platform", "linux/amd64"]}}"#,
    &["docker", "run", "debian", "true"],
    "`container.cli_extra_args`"
)]
#[case::no_command(
    SECCOMP_LAYER,
    &["docker", "run", "-d", "debian"],
    "needs the program's command"
)]
fn container_refuses(#[case] config: &str, #[case] runtime_command: &[&str], #[case] error: &str) {
    let mut container = resolve_command(cli());
    container
        .args(["container", "--config-file", "-", "--"])
        .args(runtime_command)
        .env("MIRRORD_IMPERSONATED_TARGET", "pod/mock-target")
        .env("MIRRORD_PROGRESS_MODE", "off");

    let output = spawn_with_config(&mut container, config)
        .wait_with_output()
        .unwrap();
    println!("{output:?}");

    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains(error));
}
