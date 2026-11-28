#![cfg(target_os = "linux")]
#![allow(clippy::indexing_slicing)]
//! The parts of the program's DNS that only the seccomp layer has: the supervisor's DNS server, the
//! mocked `/etc/resolv.conf` and the varlink endpoint in place of systemd-resolved's socket. The
//! behavior that both layers share, like the remote resolution and the DNS filters, is in
//! layer-tests' `tests/dns.rs`.
//!
//! The tests run the programs of `apps/dns`, and layer-tests' `resolve`, under the wrapper. The
//! remote is a [`TestIntProxy`], which resolves [`REMOTE_HOSTNAME`] to [`REMOTE_IP`], and a local
//! nameserver of the test stands for the machine's nameserver (see `dns/nameserver.rs`). The tests
//! check:
//!
//! - that the names that stay local go to the machine's nameserver, over UDP, over TCP with
//!   `options use-vc`, and after the failover from a silent nameserver to the next one, and that
//!   the remote's names don't;
//! - which `resolv.conf` the program reads: the mocked one, even through other paths to the file
//!   and after the real one has changed, and the real one when the DNS is off or the process is
//!   skipped, even when the supervisor can't read the real one;
//! - that a raw query to a magic nameserver gets its response from that nameserver, and that a raw
//!   query to the real nameserver stays local, even with `ignore_localhost` off;
//! - the program's varlink calls to systemd-resolved's socket, which the remote answers for a name
//!   that goes to the remote, and systemd-resolved, or nobody when it doesn't run, for the others;
//! - many threads that resolve names at the same time;
//! - that the TCP queries of a program that listens on the nameservers' port still go to the DNS
//!   server.
//!
//! The programs check what they see themselves, and exit with 0 only if every check passed.

mod common;
// The module is in `tests/dns/`, because Cargo builds each file right under `tests/` as a test.
#[path = "dns/nameserver.rs"]
mod nameserver;

use std::{
    ffi::OsStr,
    io::{BufRead, BufReader, Write},
    net::Ipv4Addr,
    os::unix::net::UnixListener,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use common::{app, cli, config};
use core::assert_matches;
use itertools::Itertools;
use mirrord_command::resolve_command;
use mirrord_config::{
    LayerConfig, MIRRORD_LAYER_INTPROXY_ADDR,
    feature::{fs::FsModeConfig, network::dns::DnsFilterConfig},
    target::{Target, pod::PodTarget},
    util::VecOrSingle,
};
use mirrord_layer_tests::{Flavor, Layer, TestIntProxy, TestProcess, program};
use mirrord_protocol::{
    ClientMessage, DaemonMessage,
    tcp::{DaemonTcp, LayerTcp},
};
use nameserver::{
    FIRST_IP, LOCAL_HOSTNAME, LOCAL_IP, Nameserver, RESOLV_CONF_ENV, SEARCH_DOMAIN, SECOND_IP,
};
use rstest::rstest;
use serde_json::json;
use tokio::net::TcpListener;

/// The name that the remote resolves to [`REMOTE_IP`].
const REMOTE_HOSTNAME: &str = "remote.test";

/// The address of [`REMOTE_HOSTNAME`], from TEST-NET-1.
const REMOTE_IP: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);

/// The options of the test's `resolv.conf`, which make a resolver try each nameserver once with a
/// short timeout, so that a failed lookup fails fast.
const OPTIONS: &str = "timeout:2 attempts:1";

/// The local nameserver and the configuration of a test's runs.
struct Setup {
    nameserver: Nameserver,
    config: LayerConfig,

    /// The path of the real `resolv.conf` that the supervisor reads, in place of the nameserver's.
    resolv_conf: Option<PathBuf>,
}

impl Setup {
    /// Starts a local nameserver for the test, with the harness's configuration.
    fn new() -> Self {
        Self::with_nameserver(Nameserver::start(OPTIONS))
    }

    /// Like [`Self::new`], with a nameserver that the test started.
    fn with_nameserver(nameserver: Nameserver) -> Self {
        Self {
            nameserver,
            config: config(),
            resolv_conf: None,
        }
    }

    /// Sets `feature.network.dns.filter` to a `local` filter that matches [`LOCAL_HOSTNAME`].
    fn local_dns_filter(mut self) -> Self {
        self.config.feature.network.dns.filter = Some(DnsFilterConfig::Local(VecOrSingle::Single(
            LOCAL_HOSTNAME.to_owned(),
        )));

        self
    }

    /// Starts `command` under the wrapper, with the configuration, and with the supervisor pointed
    /// at the nameserver, against a test intproxy that resolves [`REMOTE_HOSTNAME`].
    async fn start<I, S>(&self, command: I) -> (TestProcess, TestIntProxy)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let mut wrapper = tokio::process::Command::from(resolve_command(cli()));
        wrapper
            .args(["layer-linux", "wrapper", "--"])
            .args(command)
            .env(
                MIRRORD_LAYER_INTPROXY_ADDR,
                listener.local_addr().unwrap().to_string(),
            )
            .env(
                LayerConfig::RESOLVED_CONFIG_ENV,
                self.config.encode().expect("encode the configuration"),
            )
            .envs(self.nameserver.env())
            .envs(self.resolv_conf.iter().map(|path| (RESOLV_CONF_ENV, path)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let process = TestProcess::from_child(wrapper.spawn().expect("start the wrapper"), None);

        let mut intproxy = TestIntProxy::for_layer(listener, None, Layer::Seccomp).await;
        intproxy.answer_names([(REMOTE_HOSTNAME, REMOTE_IP.into())]);
        (process, intproxy)
    }

    /// Runs `command` like [`Self::start`], answers the remote requests until the intproxy exits,
    /// and expects the program to succeed.
    async fn run_ok<I, S>(&self, command: I) -> (TestProcess, TestIntProxy)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let (mut process, mut intproxy) = self.start(command).await;
        assert_eq!(intproxy.try_recv().await, None);
        process.wait_assert_success().await;
        (process, intproxy)
    }

    /// Whether the local nameserver got a query for `name`.
    fn resolved_locally(&self, name: &str) -> bool {
        self.nameserver.queries().iter().any(|query| query == name)
    }
}

/// Whether the remote resolved `name`.
fn resolved_remotely(intproxy: &TestIntProxy, name: &str) -> bool {
    intproxy
        .resolved_names()
        .iter()
        .any(|resolved| resolved.eq_ignore_ascii_case(name))
}

/// The path of layer-tests' program `resolve`, which checks the addresses of the names in its
/// arguments.
fn resolve(flavor: Flavor) -> PathBuf {
    program("layer-tests/apps/dns", "resolve", flavor)
}

/// The arguments of [`resolve`] that check the addresses of [`REMOTE_HOSTNAME`] and
/// [`LOCAL_HOSTNAME`].
fn both_names() -> [String; 2] {
    [
        format!("{REMOTE_HOSTNAME}={REMOTE_IP}"),
        format!("{LOCAL_HOSTNAME}={LOCAL_IP}"),
    ]
}

// ------------------------------------------------------------------------------------------------
// Resolution
// ------------------------------------------------------------------------------------------------

/// The supervisor forwards the queries of a name that a `local` filter matches to the machine's
/// nameserver, and the queries of the other names only to the remote.
#[rstest]
#[tokio::test]
async fn local_names(#[values(Flavor::Glibc, Flavor::Musl, Flavor::Go)] flavor: Flavor) {
    let setup = Setup::new().local_dns_filter();
    let resolve = resolve(flavor);
    let [remote, local] = both_names();
    let (_, intproxy) = setup
        .run_ok([resolve.as_os_str(), remote.as_ref(), local.as_ref()])
        .await;

    assert!(setup.resolved_locally(LOCAL_HOSTNAME));
    assert!(!setup.resolved_locally(REMOTE_HOSTNAME));
    assert!(resolved_remotely(&intproxy, REMOTE_HOSTNAME));
    assert!(!resolved_remotely(&intproxy, LOCAL_HOSTNAME));
}

/// With `options use-vc`, glibc and Go resolve over TCP, remotely and locally. musl ignores the
/// option.
#[rstest]
#[tokio::test]
async fn tcp(#[values(Flavor::Glibc, Flavor::Go)] flavor: Flavor) {
    let setup =
        Setup::with_nameserver(Nameserver::start(&format!("{OPTIONS} use-vc"))).local_dns_filter();
    let resolve = resolve(flavor);
    let [remote, local] = both_names();
    setup
        .run_ok([resolve.as_os_str(), remote.as_ref(), local.as_ref()])
        .await;

    assert!(
        setup
            .nameserver
            .tcp_queries()
            .contains(&LOCAL_HOSTNAME.to_owned()),
        "the local nameserver should get a query over TCP"
    );
}

/// The first nameserver of the `resolv.conf` never answers, so the resolvers fail over to the
/// second one, through the magic nameservers.
#[rstest]
#[tokio::test]
async fn failover(#[values(Flavor::Glibc, Flavor::Musl, Flavor::Go)] flavor: Flavor) {
    let setup = Setup::with_nameserver(Nameserver::start_after_silent("timeout:1 attempts:1"))
        .local_dns_filter();
    let resolve = resolve(flavor);
    let local = format!("{LOCAL_HOSTNAME}={LOCAL_IP}");
    setup.run_ok([resolve.as_os_str(), local.as_ref()]).await;

    assert!(
        setup.resolved_locally(LOCAL_HOSTNAME),
        "the second nameserver should get a query"
    );
}

/// Many threads or goroutines resolve names remotely and locally at the same time.
#[rstest]
#[tokio::test]
async fn stress(#[values(Flavor::Glibc, Flavor::Musl, Flavor::Go)] flavor: Flavor) {
    let setup = Setup::new().local_dns_filter();
    let stress = app("dns", "stress", flavor);
    setup
        .run_ok([stress.as_os_str(), "8".as_ref(), "20".as_ref()])
        .await;
}

/// A raw query to the real nameserver stays local, even with `ignore_localhost` off, which sends
/// the other traffic to loopback to the remote. The supervisor knows the local nameserver as the
/// real one from the test's `resolv.conf`. When the DNS is on, a program that doesn't read
/// `resolv.conf` sends such queries. When the DNS is off, every program does, because the program
/// reads the real `resolv.conf`.
#[rstest]
#[tokio::test]
async fn real_nameserver_stays_local(
    #[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor,
    #[values(true, false)] dns: bool,
) {
    let mut setup = Setup::new();
    setup.config.feature.network.dns.enabled = dns;
    setup.config.feature.network.outgoing.ignore_localhost = false;
    let address = setup.nameserver.address();
    let query = app("dns", "query", flavor);
    let (process, intproxy) = setup
        .run_ok([
            query.as_os_str(),
            address.ip().to_string().as_ref(),
            address.port().to_string().as_ref(),
            LOCAL_HOSTNAME.as_ref(),
        ])
        .await;

    process
        .assert_stdout_contains(&format!("ANSWER {LOCAL_IP}\n"))
        .await;
    assert_eq!(intproxy.resolved_names(), [] as [String; 0]);
}

/// A raw query to a magic nameserver on an unconnected socket, as musl sends it, gets the remote's
/// answer, which comes from the address of the magic nameserver.
#[rstest]
#[tokio::test]
async fn query_magic_nameserver(#[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor) {
    let setup = Setup::new();
    let query = app("dns", "query", flavor);
    let (process, _) = setup
        .run_ok([
            query.as_os_str(),
            "127.53.53.53".as_ref(),
            "53".as_ref(),
            REMOTE_HOSTNAME.as_ref(),
        ])
        .await;

    process
        .assert_stdout_contains(&format!("ANSWER {REMOTE_IP}\n"))
        .await;
}

// ------------------------------------------------------------------------------------------------
// resolv.conf
// ------------------------------------------------------------------------------------------------

/// The `LINE` lines of the program `resolv-conf`, and its `LSTAT` and `READLINK` lines.
async fn resolv_conf_lines(process: &TestProcess) -> (Vec<String>, Vec<String>) {
    let stdout = process.get_stdout().await;
    let lines = stdout
        .lines()
        .filter_map(|line| line.strip_prefix("LINE "))
        .map(str::to_owned)
        .collect();
    let link = stdout
        .lines()
        .filter(|line| line.starts_with("LSTAT ") || line.starts_with("READLINK "))
        .map(str::to_owned)
        .collect();

    (lines, link)
}

/// The `LSTAT` and `READLINK` lines that the machine's `/etc/resolv.conf` gives.
fn real_link() -> Vec<String> {
    match std::fs::read_link("/etc/resolv.conf") {
        Ok(target) => vec![
            "LSTAT symlink".to_owned(),
            format!("READLINK {}", target.display()),
        ],
        Err(..) => vec!["LSTAT file".to_owned()],
    }
}

/// The program reads the mocked `resolv.conf`, with the settings of the real one, which the
/// `resolv-conf` crate writes one option per line, and a magic nameserver, but `lstat`, `readlink`
/// and an `O_PATH` open see the real file.
#[rstest]
#[tokio::test]
async fn mocked_resolv_conf(#[values(Flavor::Glibc, Flavor::Musl, Flavor::Go)] flavor: Flavor) {
    let setup = Setup::new();
    let program = app("dns", "resolv-conf", flavor);
    let (process, _) = setup.run_ok([program]).await;

    let (lines, link) = resolv_conf_lines(&process).await;
    assert_eq!(
        lines,
        [
            "# The resolv.conf of the mirrord seccomp layer.".to_owned(),
            "nameserver 127.53.53.53".to_owned(),
            format!("search {SEARCH_DOMAIN}"),
            "options timeout:2".to_owned(),
            "options attempts:1".to_owned(),
        ]
    );
    assert_eq!(link, real_link());
}

/// The program reads the machine's real `resolv.conf` when the DNS is off, even when the fs
/// configuration sends the file to the remote, and when the process is skipped.
#[rstest]
#[tokio::test]
async fn real_resolv_conf(#[values("dns-off", "dns-off-remote-file", "skipped")] case: &str) {
    let mut setup = Setup::new();
    match case {
        "dns-off" => setup.config.feature.network.dns.enabled = false,
        "dns-off-remote-file" => {
            setup.config.feature.network.dns.enabled = false;
            setup.config.feature.fs.read_only =
                Some(VecOrSingle::Single("^/etc/resolv.conf$".to_owned()));
        }
        _ => {
            setup.config.skip_processes = Some(VecOrSingle::Single("resolv-conf-glibc".to_owned()))
        }
    }
    let program = app("dns", "resolv-conf", Flavor::Glibc);
    let (process, _) = setup.run_ok([program]).await;

    let (lines, link) = resolv_conf_lines(&process).await;
    let real = std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
    assert_eq!(lines, real.lines().collect_vec());
    assert_eq!(link, real_link());
}

/// When the DNS is off, the program runs even if the supervisor can't read the real `resolv.conf`.
/// The supervisor then reads the file only for the outgoing traffic (see
/// `real_nameserver_stays_local`).
#[rstest]
#[tokio::test]
async fn unreadable_resolv_conf(#[values(true, false)] outgoing: bool) {
    let mut setup = Setup::new();
    setup.config.feature.network.dns.enabled = false;
    setup.config.feature.network.outgoing.tcp = outgoing;
    setup.config.feature.network.outgoing.udp = outgoing;
    // A directory stands for the real `resolv.conf`, because a read of it fails.
    let unreadable = tempfile::tempdir().unwrap();
    setup.resolv_conf = Some(unreadable.path().to_owned());

    let program = app("dns", "resolv-conf", Flavor::Glibc);
    setup.run_ok([program]).await;
}

/// The program reads the mocked `resolv.conf` even through other paths to the file: relative to
/// a descriptor of `/etc`, the target of its symlinks, through `/proc/self/root`, and relative to
/// the working directory `/etc`.
#[rstest]
#[tokio::test]
async fn mocked_resolv_conf_paths(#[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor) {
    let setup = Setup::new();
    let program = app("dns", "resolv-conf-paths", flavor);
    let (process, _) = setup.run_ok([program]).await;

    let stdout = process.get_stdout().await;
    let nameservers = stdout
        .lines()
        .filter(|line| line.starts_with("NAMESERVER "))
        .collect_vec();
    assert_eq!(
        nameservers,
        ["dirfd", "target", "proc", "cwd"].map(|route| format!("NAMESERVER {route} 127.53.53.53"))
    );
}

/// When the real `resolv.conf` changes during the run, as it does with a VPN, the supervisor reads
/// it again. The cases check that:
///
/// - `forward`: the program's queries go to the new nameserver;
/// - `mock`: the mocked `resolv.conf` has the new search domain;
/// - `dns-off`: when the DNS is off, the queries to the new nameserver stay local, even with
///   `ignore_localhost` off.
///
/// A shell runs the program once the test writes a line to its stdin, after the change.
#[rstest]
#[tokio::test]
async fn resolv_conf_changes(#[values("forward", "mock", "dns-off")] case: &str) {
    let mut setup =
        Setup::with_nameserver(Nameserver::start_with_spare(OPTIONS)).local_dns_filter();
    let port = setup.nameserver.address().port().to_string();
    let local = format!("{LOCAL_HOSTNAME}={LOCAL_IP}");
    let command = match case {
        "forward" => vec![resolve(Flavor::Glibc).into_os_string(), local.into()],
        "mock" => vec![app("dns", "resolv-conf", Flavor::Glibc).into_os_string()],
        _ => {
            setup.config.feature.network.dns.enabled = false;
            setup.config.feature.network.outgoing.ignore_localhost = false;
            vec![
                app("dns", "query", Flavor::Glibc).into_os_string(),
                SECOND_IP.to_string().into(),
                port.into(),
                LOCAL_HOSTNAME.into(),
            ]
        }
    };

    let shell = ["/bin/sh", "-c", "echo WAITING; read go; exec \"$@\"", "sh"];
    let (mut process, mut intproxy) = setup
        .start(shell.iter().map(Into::into).chain(command))
        .await;
    // The test intproxy answers the requests that the supervisor makes while the shell starts, like
    // the read of the remote hostname. The shell makes none once it waits for its stdin.
    tokio::select! {
        () = process.wait_for_line_stdout(Duration::from_secs(10), "WAITING") => {}
        message = intproxy.try_recv() => panic!("unexpected message {message:?}"),
    }
    setup.nameserver.write_resolv_conf(&format!(
        "search changed.test\noptions {OPTIONS}\nnameserver {SECOND_IP}\n"
    ));
    process.write_to_stdin(b"go\n").await;
    assert_eq!(intproxy.try_recv().await, None);
    process.wait_assert_success().await;

    match case {
        "forward" => {
            assert_eq!(setup.nameserver.queries_to(FIRST_IP), [] as [String; 0]);
            assert!(
                setup
                    .nameserver
                    .queries_to(SECOND_IP)
                    .contains(&LOCAL_HOSTNAME.to_owned()),
                "the second nameserver should get the query"
            );
        }
        "mock" => {
            let (lines, _) = resolv_conf_lines(&process).await;
            assert!(
                lines.contains(&"search changed.test".to_owned()),
                "the mocked resolv.conf should have the new search domain, and has {lines:?}"
            );
        }
        _ => {
            process
                .assert_stdout_contains(&format!("ANSWER {LOCAL_IP}\n"))
                .await;
            assert_eq!(intproxy.resolved_names(), [] as [String; 0]);
        }
    }
}

// ------------------------------------------------------------------------------------------------
// systemd-resolved
// ------------------------------------------------------------------------------------------------

/// A fake systemd-resolved, which replies to every varlink call with [`FakeResolved::reply`],
/// and records the calls.
struct FakeResolved {
    /// Every varlink call so far.
    calls: Arc<Mutex<Vec<String>>>,
}

impl FakeResolved {
    /// Starts a fake systemd-resolved that listens on the socket at `path`.
    fn start(path: &Path) -> Self {
        let listener = UnixListener::bind(path).unwrap();
        let calls = Arc::<Mutex<Vec<String>>>::default();
        let seen = calls.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else {
                    continue;
                };
                let seen = seen.clone();
                thread::spawn(move || {
                    let mut reader = BufReader::new(&stream);
                    let mut call = Vec::new();
                    while matches!(reader.read_until(0, &mut call), Ok(1..)) {
                        call.pop();
                        seen.lock()
                            .unwrap()
                            .push(String::from_utf8_lossy(&call).into_owned());
                        call.clear();
                        let mut reply = Self::reply().to_string().into_bytes();
                        reply.push(0);
                        if (&stream).write_all(&reply).is_err() {
                            return;
                        }
                    }
                });
            }
        });

        Self { calls }
    }

    fn reply() -> serde_json::Value {
        json!({"parameters": {"fake": true}})
    }
}

/// The reply that the program `varlink` printed, or [`None`] when the connection has closed without
/// a reply.
async fn varlink_reply(process: &TestProcess) -> Option<serde_json::Value> {
    let stdout = process.get_stdout().await;
    if stdout.lines().any(|line| line == "DISCONNECTED") {
        return None;
    }
    let reply = stdout
        .lines()
        .find_map(|line| line.strip_prefix("REPLY "))
        .expect("the program prints a REPLY or DISCONNECTED line");

    Some(serde_json::from_str(reply).expect("the reply is JSON"))
}

/// A program that calls systemd-resolved's varlink socket itself, as glibc's NSS module `resolve`
/// does, gets the remote's answer for a name that goes to the remote, even when systemd-resolved
/// doesn't run.
#[rstest]
#[tokio::test]
async fn resolved_remote_name(#[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor) {
    let setup = Setup::new();
    let varlink = app("dns", "varlink", flavor);
    let (process, intproxy) = setup
        .run_ok([varlink.as_os_str(), REMOTE_HOSTNAME.as_ref()])
        .await;

    let expected = json!({
        "parameters": {
            "addresses": [{"family": libc::AF_INET, "address": REMOTE_IP.octets()}],
            "name": REMOTE_HOSTNAME,
            "flags": 1,
        }
    });
    assert_eq!(varlink_reply(&process).await, Some(expected));
    assert!(resolved_remotely(&intproxy, REMOTE_HOSTNAME));
}

/// A varlink call for a name that stays local goes to systemd-resolved, and the program gets its
/// reply (`running`). When systemd-resolved doesn't run, the connection closes without a reply,
/// which glibc's `resolve` module treats like a failed connect to a systemd-resolved that doesn't
/// run.
#[rstest]
#[tokio::test]
async fn resolved_local_name(
    #[values(Flavor::Glibc, Flavor::Musl)] flavor: Flavor,
    #[values(true, false)] running: bool,
) {
    let setup = Setup::new().local_dns_filter();
    let resolved = running.then(|| FakeResolved::start(&setup.nameserver.resolved_socket()));
    let varlink = app("dns", "varlink", flavor);
    let (process, intproxy) = setup
        .run_ok([varlink.as_os_str(), LOCAL_HOSTNAME.as_ref()])
        .await;

    let reply = varlink_reply(&process).await;
    match resolved {
        Some(resolved) => {
            let calls = resolved.calls.lock().unwrap().clone();
            assert_eq!(reply, Some(FakeResolved::reply()));
            assert_matches!(
                calls.as_slice(),
                [call] if call.contains(LOCAL_HOSTNAME),
                "the program should call systemd-resolved once"
            );
        }
        None => assert_eq!(reply, None, "the connection should close without a reply"),
    }
    assert!(!resolved_remotely(&intproxy, LOCAL_HOSTNAME));
}

// ------------------------------------------------------------------------------------------------
// The program's own listeners
// ------------------------------------------------------------------------------------------------

/// When a program listens on the nameservers' port with `ignore_localhost` off, its connects to the
/// magic nameservers, which are loopback addresses, still go to the DNS server. They don't go to
/// the program's own listener, which the `LD_PRELOAD` layer prefers for the other connects to
/// loopback. The run has a target, because the listener isn't subscribed without one, and its files
/// stay local, as in a targetless run.
#[tokio::test]
async fn listening_on_the_nameserver_port() {
    let mut setup = Setup::with_nameserver(Nameserver::start(&format!("{OPTIONS} use-vc")));
    setup.config.target.path = Some(Target::Pod(PodTarget {
        pod: "test-pod".to_owned(),
        container: None,
    }));
    setup.config.feature.fs.mode = FsModeConfig::LocalWithOverrides;
    setup.config.feature.network.outgoing.ignore_localhost = false;
    let program = app("dns", "resolve-while-listening", Flavor::Glibc);
    let (mut process, mut intproxy) = setup
        .start([
            program.as_os_str(),
            "53".as_ref(),
            REMOTE_HOSTNAME.as_ref(),
            REMOTE_IP.to_string().as_ref(),
        ])
        .await;

    while let Some(message) = intproxy.try_recv().await {
        match message {
            ClientMessage::Tcp(LayerTcp::PortSubscribe(port)) => {
                intproxy
                    .send(DaemonMessage::Tcp(DaemonTcp::SubscribeResult(Ok(port))))
                    .await
            }
            ClientMessage::Tcp(LayerTcp::PortUnsubscribe(..)) => {}
            other => panic!("unexpected message {other:?}"),
        }
    }
    process.wait_assert_success().await;
}
