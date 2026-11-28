#![cfg(target_os = "linux")]
//! Tests of the supervisor's connection to the intproxy: the program's session, and what happens
//! when the intproxy can't be reached or closes the connection.

mod common;

use std::{fs, net::TcpListener as StdTcpListener, time::Duration};

use common::*;
use mirrord_config::MIRRORD_LAYER_INTPROXY_ADDR;
use mirrord_layer_tests::fake_intproxy::FakeIntProxy;
use nix::{
    sys::signal::{Signal, kill},
    unistd::{Pid, getpgid},
};

/// The supervisor starts one session for the program, with the program's pid and command line.
///
/// The real intproxy keeps the session to itself, so the test plays the intproxy with layer-tests'
/// [`FakeIntProxy`], which shows the supervisor's request.
#[tokio::test(flavor = "multi_thread")]
async fn session_names_the_program() {
    let mut intproxy = FakeIntProxy::new().await;
    let dir = RunDir::new();
    let mut command = dir.command(["sh", "-c", "echo $$"]);
    // With `feature.hostname`, the shell's `uname` would read the remote hostname, which the test
    // would have to serve.
    let mut config = config();
    config.feature.hostname = false;
    set_config(&mut command, &config);
    command.env(MIRRORD_LAYER_INTPROXY_ADDR, intproxy.address().to_string());
    let running = dir.start(command);

    let connection = intproxy.try_accept(Duration::from_secs(10)).await;
    let outcome = tokio::task::spawn_blocking(|| running.wait())
        .await
        .unwrap();
    outcome.expect_code(0);
    let Some(connection) = connection else {
        panic!("the supervisor didn't start a session\n{outcome}");
    };
    let program = connection.session.process_info;
    assert_eq!(program.cmdline, ["sh", "-c", "echo $$"]);
    assert_eq!(program.pid.to_string(), outcome.stdout.trim());
}

/// When the intproxy can't be reached, the wrapper fails before the program runs.
#[test]
fn unreachable_intproxy_fails_the_run() {
    // The address gets a port that nothing listens on anymore.
    let address = StdTcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let dir = RunDir::new();
    let mut command = dir.command(["echo", "ran"]);
    command.env(MIRRORD_LAYER_INTPROXY_ADDR, address.to_string());

    let outcome = dir.run(command);
    outcome.expect_code(1).expect_stdout("");
    assert!(
        outcome
            .stderr()
            .contains("failed to connect to the intproxy"),
        "the wrapper should report the connection's error\n{outcome}"
    );
}

/// When the intproxy stops answering the handshake, the supervisor gives up and the program never
/// runs.
#[test]
fn intproxy_that_never_answers_fails_the_run() {
    // The kernel accepts the connection into the listener's backlog, and nothing reads from it.
    let silent = StdTcpListener::bind("127.0.0.1:0").unwrap();
    let dir = RunDir::new();
    let mut command = dir.command(["echo", "ran"]);
    command.env(
        MIRRORD_LAYER_INTPROXY_ADDR,
        silent.local_addr().unwrap().to_string(),
    );

    let outcome = dir.run(command);
    outcome.expect_code(1).expect_stdout("");
    assert!(
        outcome
            .stderr()
            .contains("didn't start the session in time"),
        "the wrapper should report the handshake's timeout\n{outcome}"
    );
}

/// When the intproxy closes the connection, the supervisor terminates the program with `SIGTERM`,
/// as the `LD_PRELOAD` layer does, and tells the user why. A program that ignores `SIGTERM` gets
/// `SIGKILL` after a grace period.
#[rstest::rstest]
#[case::sigterm("echo ready; exec sleep 30", Signal::SIGTERM)]
#[case::sigkill("trap '' TERM; echo ready; sleep 30 & wait; sleep 30", Signal::SIGKILL)]
fn intproxy_loss_terminates_the_program(#[case] script: &str, #[case] signal: Signal) {
    let intproxy = SessionIntproxy::start();
    let dir = RunDir::new();
    let mut command = dir.command(["sh", "-c", script]);
    command.env(MIRRORD_LAYER_INTPROXY_ADDR, intproxy.address().to_string());

    let running = dir.start(command);
    // The intproxy dies once the program is ready, which in the second case means that it ignores
    // `SIGTERM`. The supervisor executes the program only once its session has started.
    let stdout = dir.path().join("stdout");
    wait_until(Duration::from_secs(10), || {
        fs::read_to_string(&stdout)
            .is_ok_and(|stdout| stdout == "ready\n")
            .then_some(())
    })
    .expect("the program didn't start");
    intproxy.kill();

    let outcome = running.wait();
    outcome.expect_signal(signal);
    assert!(
        outcome
            .stderr()
            .contains("lost the connection to the intproxy"),
        "the wrapper should say why it terminated the program\n{outcome}"
    );
}

/// When the program dies while the intproxy starts its session, for example because a `SIGTERM`
/// killed it, the wrapper reports the program's death right away, rather than the session's
/// failure once the start times out.
#[test]
fn program_death_during_the_session_start_is_reported() {
    // The kernel accepts the connection into the listener's backlog, and nothing reads from it.
    let silent = StdTcpListener::bind("127.0.0.1:0").unwrap();
    let dir = RunDir::new();
    let mut command = dir.command(["echo", "ran"]);
    command.env(
        MIRRORD_LAYER_INTPROXY_ADDR,
        silent.local_addr().unwrap().to_string(),
    );
    let running = dir.start(command);
    let wrapper = running.pid;

    // The program joins the wrapper's process group, the job, right before the session's start.
    wait_until(Duration::from_secs(10), || {
        descendants(wrapper)
            .into_iter()
            .any(|pid| getpgid(Some(pid)) == Ok(wrapper))
            .then_some(())
    })
    .expect("the program didn't join the job");
    kill(wrapper, Signal::SIGTERM).expect("terminate the wrapper");

    // The run's timeout is shorter than the session's start timeout, so a wrapper that waited
    // for the start to time out would fail the run.
    running
        .timeout(Duration::from_secs(5))
        .wait()
        .expect_signal(Signal::SIGTERM)
        .expect_stdout("");
}

/// The program's pid stays the program's for as long as the session lasts, because the session
/// registers that pid (see [`session_names_the_program`]), and the intproxy kills the process with
/// that pid when it loses the agent. The supervisor keeps the program a zombie while the program's
/// other processes run, and only `init` reaps the program once the supervisor exits.
#[test]
fn registered_pid_stays_the_program_s() {
    let dir = RunDir::new();
    let pid_file = dir.path().join("daemon.pid");
    let outcome = dir.run(dir.command([
        "sh",
        "-c",
        &format!(
            "echo $$; sleep 30 & echo $! > '{}'",
            pid_file.to_str().expect("a UTF-8 path")
        ),
    ]));
    outcome.expect_code(0);
    let daemon = wait_until(Duration::from_secs(10), || {
        fs::read_to_string(&pid_file).ok()?.trim().parse().ok()
    })
    .map(Pid::from_raw)
    .expect("the program didn't write the daemon's pid");
    let program = Pid::from_raw(
        outcome
            .stdout
            .trim()
            .parse()
            .unwrap_or_else(|_| panic!("the program didn't print its pid\n{outcome}")),
    );

    let state_with_daemon = state(program);
    let _ = kill(daemon, Signal::SIGKILL);
    assert_eq!(
        state_with_daemon,
        Some('Z'),
        "the program's pid isn't held while its daemon runs"
    );
    let reaped = wait_until(Duration::from_secs(10), || {
        state(program).is_none().then_some(())
    });
    assert!(
        reaped.is_some(),
        "the program wasn't reaped after the supervisor exited"
    );
}
