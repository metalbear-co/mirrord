#[cfg(unix)]
use std::{
    collections::HashMap, ffi::OsStr, fs::OpenOptions, io::Write, net::SocketAddr, ops::Not,
    os::unix::ffi::OsStrExt, path::Path, time::Duration,
};

#[cfg(unix)]
use mirrord_protocol::{ClientMessage, DaemonMessage, RemoteEnvVars};
use rstest::rstest;
use tokio::net::TcpListener;
#[cfg(unix)]
use tokio::{
    io::{AsyncWriteExt, copy_bidirectional},
    net::TcpStream,
};

use mirrord_layer_tests::*;

/// Runs `cmdline` under `mirrord exec`, with `env`, and with `config` as its configuration, which
/// the CLI reads from its stdin. The program runs under `layer`.
///
/// These tests check what `mirrord exec` itself gives the program, so they run the program under
/// the seccomp layer through `mirrord exec` with `experimental.seccomp_layer`, rather than through
/// `mirrord layer-linux wrapper`, as [`Application::get_test_process`] does.
#[cfg(unix)]
async fn exec(
    layer: Layer,
    cmdline: Vec<String>,
    env: &HashMap<String, String>,
    mut config: serde_json::Value,
) -> TestProcess {
    config
        .as_object_mut()
        .expect("the configuration is a JSON object")
        .insert(
            "experimental".to_owned(),
            serde_json::json!({ "seccomp_layer": layer != Layer::Preload }),
        );

    let env = env
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();

    let mut process = run_exec(cmdline, None, None, Some(vec!["-f", "-"]), Some(env), None).await;
    // The stdin is dropped at the end of the statement, which closes the pipe, so that the CLI
    // reads the end of the configuration.
    process
        .child
        .stdin
        .take()
        .unwrap()
        .write_all(config.to_string().as_bytes())
        .await
        .unwrap();

    process
}

/// Runs `python3 apps/<script>` under `mirrord exec` and `layer` in `simple` progress mode, with
/// the layer connecting to `intproxy`.
#[cfg(unix)]
async fn exec_python(
    layer: Layer,
    intproxy: SocketAddr,
    script: &str,
    extra_env: Vec<(&str, &str)>,
) -> TestProcess {
    let script = app_script(script);
    let env = get_env(
        intproxy,
        [
            ("MIRRORD_FILE_MODE", "local"),
            ("MIRRORD_PROGRESS_MODE", "simple"),
        ]
        .into_iter()
        .chain(extra_env)
        .collect(),
    );

    exec(layer, vec![python(), script], &env, serde_json::json!({})).await
}

/// Ensures that `mirrord exec` loads the CLI's own layer into the program. The CLI finds the layer
/// in its runfiles, or, built with `standalone`, extracts the layer that it embeds to a file.
///
/// Only the `LD_PRELOAD` layer is a library that `exec` loads into the program.
#[rstest]
#[tokio::test]
async fn exec_loads_the_clis_own_layer() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let env = get_env(address, vec![("MIRRORD_FILE_MODE", "local")]);

    let env_pairs: Vec<(String, String)> = env.into_iter().collect();
    let env_refs: Vec<(&str, &str)> = env_pairs
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();

    let executable = python();
    let cmdline = vec![executable, "-c".to_owned(), "print('hi')".to_owned()];

    let mut process = run_exec(cmdline, None, None, None, Some(env_refs), None).await;

    let mut intproxy = TestIntProxy::new(listener, None).await;

    process.wait_assert_success().await;
    process.assert_stdout_contains("hi").await;
    if let Some(message) = intproxy.try_recv().await {
        panic!("unexpected message from layer: {message:?}");
    }
}

/// `mirrord exec` executes the program with the default disposition of `SIGPIPE`, as a shell does,
/// rather than with the CLI's own, which ignores it, so that a program that writes to a closed pipe
/// ends quietly.
#[cfg(unix)]
#[rstest]
#[case::preload(Layer::Preload)]
#[cfg_attr(target_os = "linux", case::seccomp(Layer::Seccomp))]
#[tokio::test]
async fn exec_gives_the_program_the_default_sigpipe(#[case] layer: Layer) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let env = get_env(
        listener.local_addr().unwrap(),
        vec![("MIRRORD_FILE_MODE", "local")],
    );

    let cmdline = vec!["apps/sigpipe/sigpipe".to_owned()];
    let mut process = exec(layer, cmdline, &env, serde_json::json!({})).await;
    let _intproxy = TestIntProxy::for_layer(listener, None, layer).await;

    process.wait_assert_success().await;
    process.assert_stdout_contains("SIGPIPE default").await;
}

/// The layer starts in a program whose environment has a variable with a name and a value that
/// aren't UTF-8. `mirrord exec` passes such a variable on to the program as it inherits it, even
/// when `feature.env.unset` unsets other variables. The program sets the variable and executes
/// Python again, so that the layer starts in the new image with the variable in its environment.
/// The new image checks the variable's bytes, and reads a remote file that doesn't exist locally,
/// which it gets only if the layer runs in it.
#[cfg(unix)]
#[rstest]
#[case::preload(Layer::Preload)]
#[cfg_attr(target_os = "linux", case::seccomp(Layer::Seccomp))]
#[tokio::test]
async fn layer_starts_with_a_variable_that_isnt_utf8(#[case] layer: Layer, config_dir: &Path) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let env = get_env(listener.local_addr().unwrap(), vec![]);
    let config = std::fs::read_to_string(config_dir.join("env_unset.json")).unwrap();
    let script = r#"
import os, sys
env = dict(os.environb)
env[b"MIRRORD_TEST_\xff"] = b"\xff"
new_image = """
import os
assert os.environb[b"MIRRORD_TEST_\\xff"] == b"\\xff"
fd = os.open("/mirrord-test-remote-only", os.O_RDONLY)
print(os.read(fd, 64).decode(), end="")
os.close(fd)
"""
os.execve(sys.executable, [sys.executable, "-c", new_image], env)
"#;
    let cmdline = vec![python(), "-c".to_owned(), script.to_owned()];

    let mut process = exec(layer, cmdline, &env, serde_json::from_str(&config).unwrap()).await;
    let mut intproxy = TestIntProxy::for_layer(listener, None, layer).await;

    // `configs/env_unset.json` sends this path, and only this one, to the remote.
    let remote_file = "/mirrord-test-remote-only";
    let remote_content = "the remote content\n";
    intproxy.expect_file_open_for_reading(remote_file, 1).await;
    intproxy.expect_single_file_read(remote_content, 1).await;
    intproxy.expect_file_close(1).await;

    process.wait_assert_success().await;
    process.assert_stdout_contains(remote_content).await;
}

/// `mirrord exec` passes on an inherited variable whose value isn't UTF-8 to the program as it is.
#[cfg(unix)]
#[rstest]
#[case::preload(Layer::Preload)]
#[cfg_attr(target_os = "linux", case::seccomp(Layer::Seccomp))]
#[tokio::test]
async fn exec_passes_on_a_variable_that_isnt_utf8(#[case] layer: Layer) {
    // The CLI inherits the test's environment, which can hold a value that `get_env` can't.
    // SAFETY: nextest runs each test in a process of its own, and the test's runtime has a single
    // thread, so no other thread reads the environment.
    unsafe { std::env::set_var("NOT_UTF8", OsStr::from_bytes(b"\xffa")) };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let env = get_env(
        listener.local_addr().unwrap(),
        vec![("MIRRORD_FILE_MODE", "local")],
    );
    let script = r#"import os, sys; sys.exit(os.environb.get(b"NOT_UTF8") != b"\xffa")"#;
    let cmdline = vec![python(), "-c".to_owned(), script.to_owned()];

    let mut process = exec(layer, cmdline, &env, serde_json::json!({})).await;
    let _intproxy = TestIntProxy::for_layer(listener, None, layer).await;

    process.wait_assert_success().await;
}

/// `Ready!` means the layer in the program has started, so `mirrord exec` prints it only once the
/// layer's session with the internal proxy is through.
#[cfg(unix)]
#[rstest]
#[case::preload(Layer::Preload)]
#[cfg_attr(target_os = "linux", case::seccomp(Layer::Seccomp))]
#[tokio::test]
async fn exec_prints_ready_only_once_the_layer_is_connected(#[case] layer: Layer) {
    // The layer connects to `gate`, which holds its session back until the test forwards it.
    let gate = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let intproxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let intproxy_address = intproxy_listener.local_addr().unwrap();
    let mut process = exec_python(
        layer,
        gate.local_addr().unwrap(),
        "up-greeter/main.py",
        vec![],
    )
    .await;

    let (layer_stream, _) = tokio::time::timeout(Duration::from_secs(30), gate.accept())
        .await
        .expect("the layer never connected")
        .unwrap();
    assert!(
        process.get_stdout().await.contains("Ready!").not(),
        "Ready! came before the layer's session was accepted"
    );

    let _intproxy = TestIntProxy::for_layer(intproxy_listener, None, layer).await;
    // Every layer session goes through, not only the first: on macOS, a framework Python's
    // `python3` is a launcher that `execve`s the real interpreter, whose layer connects again.
    tokio::spawn(async move {
        let mut layer_stream = layer_stream;
        loop {
            let mut intproxy_stream = TcpStream::connect(intproxy_address).await.unwrap();
            tokio::spawn(async move {
                let _ = copy_bidirectional(&mut layer_stream, &mut intproxy_stream).await;
            });
            match gate.accept().await {
                Ok((next, _)) => layer_stream = next,
                Err(_) => break,
            }
        }
    });

    process.wait_assert_success().await;
    let stdout = process.get_stdout().await;
    let ready = stdout.find("Ready!").expect("mirrord exec printed Ready!");
    let greeting = stdout
        .find("hello from mirrord up")
        .expect("the program ran");
    assert!(
        ready < greeting,
        "Ready! comes before the program's own output:\n{stdout}"
    );
}

/// What `apps/exec-debug-hold/main.py` prints once it runs.
#[cfg(unix)]
const HELD_PROGRAM_RAN: &str = "the held program runs";

/// What the child `apps/exec-debug-hold/main.py` starts prints once it runs.
#[cfg(unix)]
const CHILD_RAN: &str = "its child runs";

/// The diagnostic port `mirrord up` would hand the held program's `mirrord exec`.
#[cfg(unix)]
const DOTNET_PORT: &str = "/tmp/mirrord-debug-0/dotnet-1-layertest.sock";

/// Starts `apps/exec-debug-hold/main.py` under `mirrord exec`, held for a debugger the way
/// `mirrord up --debug` asks for it, and waits for the hold's announcement.
///
/// Returns the process, its intproxy, and the release path the announcement names.
///
/// Only the `LD_PRELOAD` layer holds the program for a debugger, so `mirrord exec` refuses the hold
/// under the seccomp layer.
#[cfg(unix)]
#[allow(clippy::indexing_slicing)]
async fn start_held_program() -> (TestProcess, TestIntProxy, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let process = exec_python(
        Layer::Preload,
        listener.local_addr().unwrap(),
        "exec-debug-hold/main.py",
        vec![
            ("MIRRORD_DEBUG_HOLD", "1"),
            ("MIRRORD_DEBUG_DOTNET_PORT", DOTNET_PORT),
        ],
    )
    .await;
    let intproxy = TestIntProxy::new(listener, None).await;

    let release = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            // Only a whole line: the path may still be arriving.
            let release = held_announcement(&process.get_stdout().await)
                .and_then(|hold| hold["release"].as_str().map(str::to_owned));
            match release {
                Some(release) => break release,
                None => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
    })
    .await
    .expect("the held program never announced its hold");

    (process, intproxy, release)
}

/// The JSON of the first whole `debug-hold {json}` line in `stdout`, as an IDE reads it.
#[cfg(unix)]
fn held_announcement(stdout: &str) -> Option<serde_json::Value> {
    stdout
        .split_inclusive('\n')
        .filter_map(|line| line.strip_suffix('\n')?.strip_prefix("debug-hold "))
        .find_map(|json| serde_json::from_str(json).ok())
}

/// What an IDE does once its debugger is attached: write one byte to the announced release.
#[cfg(unix)]
fn release(path: &str) {
    OpenOptions::new()
        .write(true)
        .open(path)
        .expect("the held program keeps its release open for reading")
        .write_all(b"x")
        .expect("the release accepts a byte");
}

/// A program held for a debugger announces its release after `Ready!`, under its own pid, and
/// runs only once a byte is written to the release.
#[cfg(unix)]
#[tokio::test]
#[allow(clippy::indexing_slicing)]
async fn exec_holds_the_program_until_its_release_gets_a_byte() {
    let (mut process, _intproxy, release_path) = start_held_program().await;

    let stdout = process.get_stdout().await;
    let ready = stdout.find("Ready!").expect("the layer printed Ready!");
    let announcement = stdout.find("debug-hold ").unwrap();
    assert!(
        ready < announcement,
        "Ready! comes before the hold is announced:\n{stdout}"
    );
    // `execve` keeps `mirrord exec`'s pid, so the program holds under it.
    let pid = process.child.id().unwrap();
    let hold = held_announcement(&stdout).expect("announced");
    assert_eq!(
        hold["pid"], pid,
        "the program is held under its own pid, {pid}:\n{stdout}"
    );
    assert_eq!(hold["trigger"], "process", "{stdout}");

    let ran_while_held = tokio::time::timeout(Duration::from_secs(1), async {
        while process.get_stdout().await.contains(HELD_PROGRAM_RAN).not() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        ran_while_held.is_err(),
        "the program ran before the IDE released it"
    );

    release(&release_path);

    process.wait_assert_success().await;
    process.assert_stdout_contains(HELD_PROGRAM_RAN).await;
}

/// Only the program is held: a child it starts runs at once, even one handed the program's hold
/// binding, and prints no `Ready!` of its own, even one handed the program's `Ready!` binding.
///
/// The child still inherits the diagnostic port through the `execve` hook, so a .NET program a
/// held program starts pauses at its runtime's startup. So does a child whose environment sets
/// ports of its own, as a launch profile does: the port joins them, last.
#[cfg(unix)]
#[tokio::test]
async fn a_child_of_a_held_program_is_never_held() {
    let (mut process, _intproxy, release_path) = start_held_program().await;

    release(&release_path);

    // A held child would wait for a release that never comes.
    tokio::time::timeout(Duration::from_secs(60), process.wait_assert_success())
        .await
        .expect("the program's child was held too");
    let stdout = process.get_stdout().await;
    assert!(stdout.contains(CHILD_RAN), "the child ran:\n{stdout}");
    assert!(
        stdout.contains(&format!(
            "its child's DOTNET_DiagnosticPorts: {DOTNET_PORT},connect,suspend\n"
        )),
        "the child inherits the port exec merged in:\n{stdout}"
    );
    assert!(
        stdout.contains(&format!(
            "its child's DOTNET_DiagnosticPorts: theirs,nosuspend;{DOTNET_PORT},connect,suspend\n"
        )),
        "a child with ports of its own gets the port after them:\n{stdout}"
    );
    assert_eq!(
        stdout.matches("debug-hold ").count(),
        1,
        "only the program announces a hold:\n{stdout}"
    );
    assert_eq!(
        stdout.matches("Ready!").count(),
        1,
        "only the program prints Ready!:\n{stdout}"
    );
}

/// Where the user sets their own value of a variable the pod also has, if anywhere.
#[cfg(unix)]
#[derive(Debug, Clone, Copy)]
enum UsersOwn {
    /// Nowhere: only the pod has it.
    Unset,
    /// In the environment `mirrord exec` runs in.
    Local(&'static str),
    /// In the config's `feature.env.env_file`.
    EnvFile(&'static str),
    /// In the config's `feature.env.override`.
    Override(&'static str),
}

/// The pod's environment, as the layer's fetch gets it: each .NET diagnostic-port variable, one
/// of them again in another case, and one variable that isn't a port.
#[cfg(unix)]
const POD_ENV: [(&str, &str); 6] = [
    ("DOTNET_DiagnosticPorts", "/pod/monitor.sock,suspend"),
    ("COMPlus_DiagnosticPorts", "/pod/monitor.sock,suspend"),
    ("DOTNET_DefaultDiagnosticPortSuspend", "1"),
    ("COMPlus_DefaultDiagnosticPortSuspend", "1"),
    ("dotnet_diagnosticports", "/pod/other.sock"),
    ("DOTNET_gcServer", "1"),
];

/// With `feature.env.load_from_process`, the layer fetches the pod's environment itself, and
/// drops the pod's .NET diagnostic ports as `exec`'s own fetch does: they name sockets inside the
/// pod, and one with `suspend` keeps a local runtime paused for good. The user's own values stay,
/// and the rest of the pod's environment arrives.
///
/// Each case is a run of its own, a short one, so a failure names the one variable it's about.
#[cfg(unix)]
#[rstest]
// The user's own value stays, wherever they set it.
#[case::a_local_value_stays(
    "DOTNET_DiagnosticPorts",
    UsersOwn::Local("mine,nosuspend"),
    Some("mine,nosuspend")
)]
#[case::an_env_file_value_stays(
    "COMPlus_DiagnosticPorts",
    UsersOwn::EnvFile("from-env-file"),
    Some("from-env-file")
)]
#[case::an_override_stays(
    "DOTNET_DefaultDiagnosticPortSuspend",
    UsersOwn::Override("0"),
    Some("0")
)]
// The pod's own value is dropped.
#[case::the_pods_suspend_is_dropped("COMPlus_DefaultDiagnosticPortSuspend", UsersOwn::Unset, None)]
// The drop matches names without case, as the CLI's does.
#[case::another_casing_is_dropped("dotnet_diagnosticports", UsersOwn::Unset, None)]
// The odd one out: a variable that isn't a port arrives.
#[case::the_rest_of_the_pods_environment_arrives("DOTNET_gcServer", UsersOwn::Unset, Some("1"))]
#[tokio::test]
async fn the_layers_own_env_fetch_drops_only_the_pods_diagnostic_ports(
    #[case] name: &'static str,
    #[case] users_own: UsersOwn,
    #[case] expected: Option<&str>,
) {
    let dir = tempfile::tempdir().expect("a temp dir");
    let mut local = vec![("MIRRORD_FILE_MODE", "local")];
    let mut env_config = serde_json::Map::new();
    env_config.insert("load_from_process".to_owned(), serde_json::json!(true));
    match users_own {
        UsersOwn::Unset => {}
        UsersOwn::Local(value) => local.push((name, value)),
        UsersOwn::EnvFile(value) => {
            let env_file = dir.path().join("app.env");
            std::fs::write(&env_file, format!("{name}={value}\n"))
                .expect("the env file is written");
            env_config.insert("env_file".to_owned(), serde_json::json!(env_file));
        }
        UsersOwn::Override(value) => {
            let mut overrides = serde_json::Map::new();
            overrides.insert(name.to_owned(), serde_json::json!(value));
            env_config.insert("override".to_owned(), serde_json::Value::Object(overrides));
        }
    }
    let config = dir.path().join("mirrord.json");
    std::fs::write(
        &config,
        serde_json::json!({ "feature": { "env": env_config } }).to_string(),
    )
    .expect("the config is written");

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let env = get_env(listener.local_addr().unwrap(), local);
    let env = env
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    let cmdline = vec![
        python(),
        app_script("print-env-var/main.py"),
        name.to_owned(),
    ];
    let mut process = run_exec(
        cmdline,
        None,
        None,
        Some(vec!["--config-file", config.to_str().unwrap()]),
        Some(env),
        None,
    )
    .await;
    let mut intproxy = TestIntProxy::new(listener, None).await;

    match intproxy.recv().await {
        ClientMessage::GetEnvVarsRequest(..) => {}
        other => panic!("the layer fetches the pod's environment first, not {other:?}"),
    }
    intproxy
        .send(DaemonMessage::GetEnvVarsResponse(Ok(RemoteEnvVars(
            POD_ENV
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
        ))))
        .await;

    process.wait_assert_success().await;
    let stdout = process.get_stdout().await;
    // The script prints Python's `None` for an unset variable.
    let reads = format!("{name}={}\n", expected.unwrap_or("None"));
    assert!(
        stdout.contains(&reads),
        "the program reads {}:\n{stdout}",
        reads.trim_end()
    );
}
