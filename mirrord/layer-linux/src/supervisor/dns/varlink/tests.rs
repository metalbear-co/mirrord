#![allow(clippy::indexing_slicing)]

use std::{
    io::{Read, Write},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use mirrord_config::{feature::network::dns::DnsFilterConfig, util::VecOrSingle};
use mirrord_layer_lib::{setup::LayerSetup, socket::get_hostname_for_ip};
use nix::{
    sys::wait::{WaitStatus, waitpid},
    unistd::{ForkResult, fork},
};
use socket2::SockAddr;
use tokio::{task::LocalSet, time::timeout};

use super::{
    super::{
        DnsServer, ProxyClient,
        tests::{
            REMOTE_IP, REMOTE_NAME, dead_upstream, default_answer, kept_path, proxy_with,
            resolv_conf_of, setup,
        },
    },
    *,
};

/// A name that stays local.
const LOCAL_NAME: &str = "local.test";

/// A name that the fake intproxy doesn't know.
const MISSING_NAME: &str = "missing.test";

/// The reply of the fake systemd-resolved to a call without `more`.
fn fake_reply() -> Value {
    json!({"parameters": {"fake": true}})
}

/// Starts a fake systemd-resolved, which replies to each call with [`fake_reply`]. It replies to
/// a call with `more` with three replies, of which the first two have `continues`, and doesn't
/// reply to a call with `oneway`. Returns the path of its socket, and the calls that it got.
async fn fake_resolved() -> (PathBuf, Arc<Mutex<Vec<Value>>>) {
    let path = kept_path("io.systemd.Resolve");
    let listener = UnixListener::bind(&path).unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut stream = BufReader::new(stream);
                while let Some(raw) = read_message(&mut stream).await.unwrap() {
                    let call: Value = serde_json::from_slice(&raw).unwrap();
                    seen.lock().unwrap().push(call.clone());
                    let replies = if call["oneway"] == true {
                        vec![]
                    } else if call["more"] == true {
                        vec![
                            json!({"parameters": {"index": 0}, "continues": true}),
                            json!({"parameters": {"index": 1}, "continues": true}),
                            json!({"parameters": {"index": 2}}),
                        ]
                    } else {
                        vec![fake_reply()]
                    };
                    for reply in replies {
                        write_message(stream.get_mut(), reply.to_string().as_bytes())
                            .await
                            .unwrap();
                    }
                }
            });
        }
    });
    (path, calls)
}

/// Starts a server, with systemd-resolved at `resolved`, and returns the address of its
/// varlink endpoint.
fn spawn_server(setup: &'static LayerSetup, proxy: ProxyClient, resolved: PathBuf) -> SockAddr {
    let dns = &setup.layer_config().feature.network.dns;
    let resolv_conf = resolv_conf_of(&[dead_upstream()], "");
    let server = DnsServer::bind(resolv_conf, resolved, dns, None).unwrap();
    let endpoint = server.redirection().unwrap().varlink;
    tokio::task::spawn_local(server.run(proxy, setup));
    endpoint
}

/// Returns the setup where every name except [`LOCAL_NAME`] goes to the remote, a fake intproxy
/// with the [default answers](default_answer), and the number of the intproxy's lookups.
fn local_filter() -> (&'static LayerSetup, ProxyClient, Arc<AtomicUsize>) {
    let filter = DnsFilterConfig::Local(VecOrSingle::Single(LOCAL_NAME.to_owned()));
    let setup = setup(Some(filter), true);
    let (proxy, lookups) = proxy_with(Duration::from_secs(5), default_answer);
    (setup, proxy, lookups)
}

/// Connects to the endpoint. The endpoint serves the connection, because the test process runs
/// the endpoint, so the connection's peer credentials have the PID that the endpoint expects from
/// the supervisor.
fn connect(endpoint: &SockAddr) -> BufReader<UnixStream> {
    let socket = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
    socket.connect(endpoint).unwrap();
    socket.set_nonblocking(true).unwrap();
    let stream = std::os::unix::net::UnixStream::from(OwnedFd::from(socket));
    BufReader::new(UnixStream::from_std(stream).unwrap())
}

/// The next reply on the connection, [`None`] when the endpoint closed it.
async fn reply(client: &mut BufReader<UnixStream>) -> Option<Value> {
    let raw = timeout(Duration::from_secs(5), read_message(client))
        .await
        .expect("a reply in time")
        .unwrap()?;
    Some(serde_json::from_slice(&raw).unwrap())
}

/// A call of `ResolveHostname`, like glibc's `resolve` module makes it.
fn resolve(name: &str, family: libc::c_int, flags: u64) -> Value {
    json!({
        "method": RESOLVE_HOSTNAME,
        "parameters": {"name": name, "family": family, "flags": flags, "ifindex": 0}
    })
}

/// The endpoint answers the calls of `ResolveHostname` for the names that go to the remote as
/// systemd-resolved would, with the shared lookups and the reverse mapping. It forwards the other
/// calls verbatim to systemd-resolved, and forwards systemd-resolved's replies back, including
/// several replies to a call with `more` and none to a call with `oneway`. The test sends all the
/// calls before it reads the first reply, and checks that the replies come in the order of the
/// calls.
#[tokio::test]
async fn answers_and_forwards() {
    LocalSet::new()
        .run_until(async {
            let (setup, proxy, lookups) = local_filter();
            let (resolved, forwarded) = fake_resolved().await;
            let endpoint = spawn_server(setup, proxy, resolved);
            let mut client = connect(&endpoint);

            let remote_answer = json!({
                "parameters": {
                    "addresses": [{"family": libc::AF_INET, "address": REMOTE_IP.octets()}],
                    "name": REMOTE_NAME,
                    "flags": ResolvedFlags::DNS.bits(),
                }
            });
            let no_record = json!({
                "error": "io.systemd.Resolve.NoSuchResourceRecord",
                "parameters": {},
            });
            let nxdomain =
                json!({"error": "io.systemd.Resolve.DNSError", "parameters": {"rcode": 3}});
            let more = json!({"method": "io.systemd.Resolve.BrowseServices", "more": true});
            let mut oneway = resolve(REMOTE_NAME, libc::AF_INET, 0);
            oneway["oneway"] = true.into();
            let reverse = json!({
                "method": "io.systemd.Resolve.ResolveAddress",
                "parameters": {"family": libc::AF_INET, "address": REMOTE_IP.octets()},
            });
            let llmnr_only = 1 << 1;
            // The calls and their replies, with `None` as the reply of a forwarded call.
            let calls = [
                (
                    resolve(REMOTE_NAME, libc::AF_UNSPEC, 0),
                    Some(remote_answer.clone()),
                ),
                (resolve(REMOTE_NAME, libc::AF_INET6, 0), Some(no_record)),
                (resolve(MISSING_NAME, libc::AF_INET, 0), Some(nxdomain)),
                (resolve(LOCAL_NAME, libc::AF_UNSPEC, 0), None),
                (resolve(REMOTE_NAME, 99, 0), None),
                (
                    resolve(
                        REMOTE_NAME,
                        libc::AF_UNSPEC,
                        ResolvedFlags::NO_NETWORK.bits(),
                    ),
                    None,
                ),
                (resolve(REMOTE_NAME, libc::AF_UNSPEC, llmnr_only), None),
                (resolve("198.51.100.1", libc::AF_UNSPEC, 0), None),
                (oneway, None),
                (reverse, None),
                (more, None),
                (resolve(REMOTE_NAME, libc::AF_INET, 0), Some(remote_answer)),
            ];
            for (call, _) in &calls {
                write_message(client.get_mut(), call.to_string().as_bytes())
                    .await
                    .unwrap();
            }

            for (call, expected) in &calls {
                let replies = match (call, expected) {
                    (_, Some(expected)) => vec![expected.clone()],
                    _ if call["oneway"] == true => vec![],
                    _ if call["more"] == true => vec![
                        json!({"parameters": {"index": 0}, "continues": true}),
                        json!({"parameters": {"index": 1}, "continues": true}),
                        json!({"parameters": {"index": 2}}),
                    ],
                    _ => vec![fake_reply()],
                };
                for expected in replies {
                    assert_eq!(
                        reply(&mut client).await,
                        Some(expected),
                        "the reply to {call}"
                    );
                }
            }

            let expected_forwarded = calls
                .iter()
                .filter(|(_, reply)| reply.is_none())
                .map(|(call, _)| call.clone())
                .collect_vec();
            assert_eq!(*forwarded.lock().unwrap(), expected_forwarded);
            // The intproxy gets the A and AAAA lookups of `remote.test` and the A lookup of
            // `missing.test`, because the endpoint answers the last call from the first lookup.
            assert_eq!(lookups.load(Ordering::Relaxed), 3);
            assert_eq!(
                get_hostname_for_ip(REMOTE_IP.into()).as_deref(),
                Some(REMOTE_NAME)
            );
        })
        .await;
}

/// When systemd-resolved doesn't run, the endpoint still answers the names that go to the
/// remote, and closes the connection at the first call that it would forward.
#[tokio::test]
async fn without_resolved() {
    LocalSet::new()
        .run_until(async {
            let (setup, proxy, _) = local_filter();
            let endpoint = spawn_server(setup, proxy, kept_path("io.systemd.Resolve"));
            let mut client = connect(&endpoint);

            for call in [
                resolve(REMOTE_NAME, libc::AF_INET, 0),
                resolve(LOCAL_NAME, libc::AF_INET, 0),
            ] {
                write_message(client.get_mut(), call.to_string().as_bytes())
                    .await
                    .unwrap();
            }
            let answer = reply(&mut client).await.expect("the remote answer");
            assert_eq!(answer["parameters"]["name"], REMOTE_NAME);
            assert_eq!(reply(&mut client).await, None);
        })
        .await;
}

/// The endpoint sends the name of a call with `SD_RESOLVED_NO_SEARCH` to the remote with a final
/// dot, so that the remote's resolver doesn't append the pod's search domains. It sends the name
/// of a call without the flag as the program gave it.
#[tokio::test]
async fn no_search() {
    LocalSet::new()
        .run_until(async {
            let filter = DnsFilterConfig::Local(VecOrSingle::Single(LOCAL_NAME.to_owned()));
            let setup = setup(Some(filter), true);
            let nodes = Arc::new(Mutex::new(Vec::new()));
            let seen = nodes.clone();
            let (proxy, _) = proxy_with(Duration::from_secs(5), move |request| {
                seen.lock().unwrap().push(request.node.clone());
                default_answer(request)
            });
            let endpoint = spawn_server(setup, proxy, PathBuf::new());
            let mut client = connect(&endpoint);

            for flags in [0, ResolvedFlags::NO_SEARCH.bits()] {
                let call = resolve("db", libc::AF_INET, flags);
                write_message(client.get_mut(), call.to_string().as_bytes())
                    .await
                    .unwrap();
                reply(&mut client)
                    .await
                    .unwrap_or_else(|| panic!("no reply to {call}"));
            }

            assert_eq!(*nodes.lock().unwrap(), ["db", "db."]);
        })
        .await;
}

/// The endpoint closes the connections that another process made, without an answer.
#[tokio::test]
async fn answers_only_the_supervisor() {
    LocalSet::new()
        .run_until(async {
            let (setup, proxy, lookups) = local_filter();
            let endpoint = spawn_server(setup, proxy, PathBuf::new());
            let mut call = resolve(REMOTE_NAME, libc::AF_INET, 0)
                .to_string()
                .into_bytes();
            call.push(0);

            // SAFETY: the child only makes syscalls, which are safe after the fork of a process with
            // threads.
            let child = match unsafe { fork() }.expect("fork") {
                ForkResult::Parent { child } => child,
                ForkResult::Child => {
                    let read = || {
                        let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
                        socket.set_read_timeout(Some(Duration::from_secs(5)))?;
                        socket.connect(&endpoint)?;
                        (&socket).write_all(&call)?;
                        (&socket).read(&mut [0; 64])
                    };
                    let code = match read() {
                        Ok(0) => 0,
                        // The endpoint closes the connection without reading the call, and closing a
                        // socket with unread data resets the connection.
                        Err(error)
                            if matches!(
                                error.kind(),
                                io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe
                            ) =>
                        {
                            0
                        }
                        Ok(..) => 1,
                        Err(..) => 2,
                    };
                    // `_exit`, because the forked child must not run the exit handlers or the destructors
                    // of the test process.
                    unsafe { libc::_exit(code) };
                }
            };

            let status = tokio::task::spawn_blocking(move || waitpid(child, None))
                .await
                .unwrap()
                .expect("waitpid");
            assert_eq!(
                status,
                WaitStatus::Exited(child, 0),
                "the other process got an answer, or failed"
            );
            assert_eq!(lookups.load(Ordering::Relaxed), 0);
        })
        .await;
}

/// The endpoint makes a remote lookup of its own for a call with `SD_RESOLVED_NO_CACHE`, rather
/// than take the result of the previous lookup of the name. It answers a call without the flag
/// from the previous lookup.
#[tokio::test]
async fn no_cache() {
    LocalSet::new()
        .run_until(async {
            let (setup, proxy, lookups) = local_filter();
            let endpoint = spawn_server(setup, proxy, PathBuf::new());
            let mut client = connect(&endpoint);

            for flags in [0, 0, ResolvedFlags::NO_CACHE.bits(), 0] {
                let call = resolve(REMOTE_NAME, libc::AF_INET, flags);
                write_message(client.get_mut(), call.to_string().as_bytes())
                    .await
                    .unwrap();
                reply(&mut client)
                    .await
                    .unwrap_or_else(|| panic!("no reply to {call}"));
            }

            assert_eq!(lookups.load(Ordering::Relaxed), 2);
        })
        .await;
}
