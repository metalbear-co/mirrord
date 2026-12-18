//! Runs `mirrord up` itself, against the test intproxy instead of a cluster.
//!
//! Every service is a `mirrord exec` child of `mirrord up`, and all of them connect to the same
//! [`TestIntProxy`]: the children inherit `MIRRORD_TEST_INTPROXY_ADDR`, and `mirrord up` never
//! talks to the cluster when every service names its target.

#[cfg(windows)]
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::{
    collections::{HashMap, HashSet},
    fs,
    ops::Not,
    path::Path,
    time::Duration,
};

use mirrord_config::MIRRORD_TEST_INTPROXY_ADDR;
use mirrord_test_utils::run_command::run_mirrord;
#[cfg(unix)]
use nix::{sys::signal::kill, unistd::Pid};
use tempfile::TempDir;
use tokio::net::TcpListener;
#[cfg(windows)]
use winapi::{
    shared::{minwindef::FALSE, winerror::WAIT_TIMEOUT},
    um::{processthreadsapi::OpenProcess, synchapi::WaitForSingleObject, winnt::SYNCHRONIZE},
};

use mirrord_layer_tests::*;

/// One `services` entry of a `mirrord-up.yaml` that runs the python app `apps/<script>`
/// with `args`.
///
/// Files stay local and DNS is not remote, as the test intproxy answers neither.
fn service(python: &str, name: &str, script: &str, args: &[&Path]) -> String {
    let script = app_script(script);
    let command = [python, script.as_str()]
        .into_iter()
        .chain(args.iter().map(|arg| arg.to_str().unwrap()))
        .collect::<Vec<_>>();
    let command = serde_json::to_string(&command).unwrap();
    format!(
        r#"
  {name}:
    target:
      path: pod/mock-target
    default_mode: mirror
    config_patch:
      feature:
        fs:
          mode: local
        network:
          dns: false
    run:
      command: {command}
"#
    )
}

/// Runs `mirrord up` on a `mirrord-up.yaml` in `directory` with the given `services` entries.
async fn run_up(directory: &Path, services: &[String]) -> (TestProcess, TestIntProxy) {
    let config = directory.join("mirrord-up.yaml");
    write_config(&config, services);
    start_up(directory, &config, "test", &[]).await
}

fn write_config(config: &Path, services: &[String]) {
    fs::write(
        config,
        format!(
            "common:\n  telemetry: false\n  operator: false\nservices:{}",
            services.concat()
        ),
    )
    .unwrap();
}

async fn start_up(
    home: &Path,
    config: &Path,
    key: &str,
    names: &[&str],
) -> (TestProcess, TestIntProxy) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let env = HashMap::from([
        (MIRRORD_TEST_INTPROXY_ADDR, address.as_str()),
        ("MIRRORD_CHECK_VERSION", "false"),
        ("HOME", home.to_str().unwrap()),
        ("USERPROFILE", home.to_str().unwrap()),
    ]);
    let mut args = vec!["up", "-f", config.to_str().unwrap(), "-k", key, "--no-ui"];
    args.extend_from_slice(names);
    let process = run_mirrord(args, env, None).await;

    (process, TestIntProxy::new(listener, None).await)
}

fn registrations(home: &Path) -> Vec<HashSet<u32>> {
    fs::read_dir(home.join(".mirrord/mirrord-up"))
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path().join("session.json");
            let mut state: HashMap<String, HashSet<u32>> =
                serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            state.remove("supervisor_pids").unwrap()
        })
        .collect()
}

/// A service's process, opened while it is known to be running.
///
/// On Windows the open handle keeps the PID from being reused, so a check after shutdown cannot
/// mistake another process for the service. Unix does not hand out a PID again this soon.
#[cfg(windows)]
struct Process(OwnedHandle);

#[cfg(windows)]
impl Process {
    fn open(pid: u32) -> Self {
        let handle = unsafe { OpenProcess(SYNCHRONIZE, FALSE, pid) };
        assert!(
            handle.is_null().not(),
            "failed to open process {pid}: {}",
            std::io::Error::last_os_error()
        );
        Self(unsafe { OwnedHandle::from_raw_handle(handle.cast()) })
    }

    fn is_running(&self) -> bool {
        unsafe { WaitForSingleObject(self.0.as_raw_handle().cast(), 0) == WAIT_TIMEOUT }
    }
}

#[cfg(unix)]
struct Process(Pid);

#[cfg(unix)]
impl Process {
    fn open(pid: u32) -> Self {
        Self(Pid::from_raw(pid as i32))
    }

    fn is_running(&self) -> bool {
        kill(self.0, None).is_ok()
    }
}

#[tokio::test]
async fn up_prefixes_service_output_and_ends_with_the_service() {
    let directory = TempDir::new().unwrap();
    let python = python();
    let (mut up, _intproxy) = run_up(
        directory.path(),
        &[service(&python, "greeter", "up-greeter/main.py", &[])],
    )
    .await;

    tokio::time::timeout(Duration::from_secs(30), up.wait_assert_success())
        .await
        .expect("mirrord up did not end with its service");
    assert!(registrations(directory.path()).is_empty());
    up.assert_stdout_contains("greeter: Ready!").await;
    up.assert_stdout_contains("greeter: hello from mirrord up")
        .await;
}

#[tokio::test]
async fn up_reports_a_crashed_service_and_stops_the_others() {
    let directory = TempDir::new().unwrap();
    let python = python();
    let pid_file = directory.path().join("sleeper.pid");
    let partial = directory.path().join("sleeper.partial");
    let release = directory.path().join("release");
    let (mut up, _intproxy) = run_up(
        directory.path(),
        &[
            service(
                &python,
                "sleeper",
                "up-sleeper/main.py",
                &[&partial, &pid_file],
            ),
            service(&python, "failing", "up-failing/main.py", &[&release]),
        ],
    )
    .await;

    // The other service crashes only once the sleeper is open here, so `mirrord up` has a
    // running service to stop and the test can tell whether it did.
    tokio::time::timeout(Duration::from_secs(30), async {
        while pid_file.exists().not() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the sleeper service never started");
    let sleeper = Process::open(fs::read_to_string(&pid_file).unwrap().parse().unwrap());
    fs::write(&release, []).unwrap();

    tokio::time::timeout(Duration::from_secs(30), up.wait_assert_fail())
        .await
        .expect("mirrord up did not stop the remaining service");
    up.assert_stderr_contains("Service failing crashed").await;
    assert!(
        sleeper.is_running().not(),
        "the sleeper service must be stopped with the session"
    );
}

#[tokio::test]
async fn up_unregisters_only_the_exiting_supervisor() {
    let home = TempDir::new().unwrap();
    let home = home.path();
    let config = home.join("mirrord-up.yaml");
    let first = home.join("first");
    let rest = home.join("rest");
    let python = python();
    write_config(
        &config,
        &[
            service(&python, "api", "up-failing/main.py", &[&first]),
            service(&python, "web", "up-failing/main.py", &[&rest]),
        ],
    );

    // Each service waits for its release file so that we can inspect the store between exits.
    let (mut api, _api_proxy) = start_up(home, &config, "test", &["api"]).await;
    let (mut web, _web_proxy) = start_up(home, &config, "test", &["web"]).await;
    let (mut other, _other_proxy) = start_up(home, &config, "other", &["web"]).await;
    let timeout = Duration::from_secs(30);
    api.wait_for_line_stdout(timeout, "api: Ready!").await;
    web.wait_for_line_stdout(timeout, "web: Ready!").await;
    other.wait_for_line_stdout(timeout, "web: Ready!").await;

    let api_pid = api.child.id().unwrap();
    let web_pid = web.child.id().unwrap();
    let other_pid = other.child.id().unwrap();
    let stores = registrations(home);
    assert_eq!(stores.len(), 2);
    assert!(stores.contains(&HashSet::from([api_pid, web_pid])));
    assert!(stores.contains(&HashSet::from([other_pid])));

    fs::write(first, []).unwrap();
    api.wait_assert_fail().await;
    let stores = registrations(home);
    assert_eq!(stores.len(), 2);
    assert!(stores.contains(&HashSet::from([web_pid])));
    assert!(stores.contains(&HashSet::from([other_pid])));

    fs::write(rest, []).unwrap();
    web.wait_assert_fail().await;
    other.wait_assert_fail().await;
    assert!(registrations(home).is_empty());
}
