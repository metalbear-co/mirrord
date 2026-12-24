//! Integration tests for `mirrord-hook` (the pure-Rust hooking backend selected via
//! `experimental.native_hooks`) using Frida (`experimental.native_hooks = false`) as oracle.
//!
//! Each test runs a real sample application twice—once with Frida and once with the native
//! backend—and verifies that the intercepted protocol exchanges and application outputs match.

#![cfg(target_family = "unix")]
#![warn(clippy::indexing_slicing)]

use std::net::{IpAddr, SocketAddr};

use libc::pid_t;
use mirrord_layer_tests::*;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
use mirrord_protocol::tcp::LayerTcpSteal;
use mirrord_protocol::{
    ClientMessage, DaemonMessage, DnsLookupError, FileRequest, FileResponse,
    ResolveErrorKindInternal::NoRecordsFound,
    dns::{DnsLookup, GetAddrInfoRequestV2, GetAddrInfoResponse, LookupRecord},
    file::*,
    outgoing::{
        DaemonRead, LayerWrite,
        udp::{DaemonUdpOutgoing, LayerUdpOutgoing},
    },
};
use nix::{
    sys::signal::{self, Signal},
    unistd::Pid,
};
use rstest::rstest;
use tempfile::TempDir;

async fn write_config(
    dir: &TempDir,
    name: &str,
    mut value: serde_json::Value,
) -> std::path::PathBuf {
    let path = dir.path().join(name);
    if !value.is_object() {
        value = serde_json::json!({});
    }
    tokio::fs::write(&path, serde_json::to_string_pretty(&value).unwrap())
        .await
        .expect("failed writing test config");
    path
}

fn backend_config(use_native: bool) -> serde_json::Value {
    serde_json::json!({
        "experimental": {
            "native_hooks": use_native
        }
    })
}

async fn run_pwrite_once(use_native: bool) -> (String, Vec<u8>) {
    let dir = tempfile::tempdir().unwrap();
    let config_path = write_config(
        &dir,
        if use_native {
            "native.json"
        } else {
            "frida.json"
        },
        backend_config(use_native),
    )
    .await;

    let (mut test_process, mut intproxy) = Application::RustFileOps
        .start_process(
            vec![("MIRRORD_FILE_READ_WRITE_PATTERN", "/tmp/test_file.txt")],
            Some(&config_path),
        )
        .await;

    let fd = 1;
    intproxy
        .expect_file_open_with_options(
            "/tmp/test_file.txt",
            fd,
            OpenOptionsInternal {
                read: false,
                write: true,
                append: false,
                truncate: false,
                create: true,
                create_new: false,
            },
        )
        .await;

    let written = match intproxy.recv().await {
        ClientMessage::FileRequest(FileRequest::Write(WriteFileRequest {
            fd: req_fd,
            write_bytes,
        })) => {
            assert_eq!(req_fd, fd);
            let bytes = write_bytes.into_vec();
            intproxy
                .send(DaemonMessage::File(FileResponse::Write(Ok(
                    WriteFileResponse {
                        written_amount: bytes.len() as u64,
                    },
                ))))
                .await;
            bytes
        }
        other => panic!("unexpected message (native={use_native}): {other:?}"),
    };

    // Consume remaining fileops requests until the app exits (different apps/OSes may issue extra
    // opens/reads/closes after the first write).
    loop {
        tokio::select! {
            msg = intproxy.try_recv() => {
                let Some(msg) = msg else { break; };
                match msg {
                    ClientMessage::FileRequest(FileRequest::Close(_)) => {}
                    ClientMessage::FileRequest(FileRequest::Open(OpenFileRequest { .. })) => {
                        intproxy
                            .send(DaemonMessage::File(FileResponse::Open(Ok(
                                OpenFileResponse { fd: 2 },
                            ))))
                            .await;
                    }
                    ClientMessage::FileRequest(FileRequest::Read(ReadFileRequest { .. })) => {
                        intproxy
                            .send(DaemonMessage::File(FileResponse::Read(Ok(
                                ReadFileResponse {
                                    bytes: b"hello".to_vec().into(),
                                    read_amount: 5,
                                },
                            ))))
                            .await;
                    }
                    ClientMessage::FileRequest(FileRequest::Write(WriteFileRequest { write_bytes, .. })) => {
                        intproxy
                            .send(DaemonMessage::File(FileResponse::Write(Ok(
                                WriteFileResponse {
                                    written_amount: write_bytes.len() as u64,
                                },
                            ))))
                            .await;
                    }
                    ClientMessage::FileRequest(FileRequest::WriteLimited(WriteLimitedFileRequest { write_bytes, .. })) => {
                        intproxy
                            .send(DaemonMessage::File(FileResponse::WriteLimited(Ok(
                                WriteFileResponse {
                                    written_amount: write_bytes.len() as u64,
                                },
                            ))))
                            .await;
                    }
                    ClientMessage::FileRequest(FileRequest::ReadLimited(ReadLimitedFileRequest { .. })) => {
                        intproxy
                            .send(DaemonMessage::File(FileResponse::ReadLimited(Ok(
                                ReadFileResponse {
                                    bytes: b"hello".to_vec().into(),
                                    read_amount: 5,
                                },
                            ))))
                            .await;
                    }
                    ClientMessage::FileRequest(FileRequest::Seek(_)) => {
                        intproxy
                            .send(DaemonMessage::File(FileResponse::Seek(Ok(
                                SeekFileResponse { result_offset: 0 },
                            ))))
                            .await;
                    }
                    ClientMessage::FileRequest(FileRequest::Xstat(_)) => {
                        intproxy
                            .send(DaemonMessage::File(FileResponse::Xstat(Ok(
                                XstatResponse {
                                    metadata: MetadataInternal::default(),
                                },
                            ))))
                            .await;
                    }
                    _ => {}
                }
            }
            _ = test_process.wait() => {
                break;
            }
        }
    }

    let stdout = test_process.get_stdout().await;
    (stdout, written)
}

/// Compares variadic file hooks (`open`, `write`, `close`, etc.) against Frida as oracle.
#[tokio::test]
async fn oracle_rust_fileops() {
    let _tracing = init_tracing();
    let (_, frida_written) = run_pwrite_once(false).await;
    let (_, native_written) = run_pwrite_once(true).await;
    assert_eq!(native_written, frida_written);
}

async fn run_outgoing_udp_once(use_native: bool) -> Vec<(SocketAddr, Vec<u8>)> {
    let dir = tempfile::tempdir().unwrap();
    let config_path = write_config(
        &dir,
        if use_native {
            "native.json"
        } else {
            "frida.json"
        },
        backend_config(use_native),
    )
    .await;

    let (mut test_process, mut intproxy) = Application::RustOutgoingUdp
        .start_process(vec![], Some(&config_path))
        .await;

    let peers = RUST_OUTGOING_PEERS
        .split(',')
        .map(|s| s.parse::<SocketAddr>().unwrap())
        .collect::<Vec<_>>();

    let mut observed = Vec::with_capacity(peers.len());
    for (connection_id, peer) in peers.into_iter().enumerate() {
        let connection_id = connection_id as u64;
        let (uid, addr) = intproxy.recv_udp_connect().await;
        assert_eq!(addr, peer);
        intproxy
            .send_udp_connect_ok(
                uid,
                connection_id,
                addr,
                RUST_OUTGOING_LOCAL.parse().unwrap(),
            )
            .await;

        let msg = intproxy.recv().await;
        let ClientMessage::UdpOutgoing(LayerUdpOutgoing::Write(LayerWrite {
            connection_id: response_connection_id,
            bytes,
        })) = msg
        else {
            panic!("invalid UDP message (native={use_native}): {msg:?}");
        };
        assert_eq!(response_connection_id, connection_id);
        observed.push((addr, bytes.to_vec()));

        intproxy
            .send(DaemonMessage::UdpOutgoing(DaemonUdpOutgoing::Read(Ok(
                DaemonRead {
                    connection_id,
                    bytes,
                },
            ))))
            .await;
        intproxy
            .send(DaemonMessage::UdpOutgoing(DaemonUdpOutgoing::Close(
                connection_id,
            )))
            .await;
    }

    test_process.wait_assert_success().await;
    observed
}

/// Compares socket/UDP hooks (`socket`, `connect`, `send`, `recv`, `close`) against Frida.
#[tokio::test]
async fn oracle_outgoing_udp() {
    let _tracing = init_tracing();
    let frida = run_outgoing_udp_once(false).await;
    let native = run_outgoing_udp_once(true).await;
    assert_eq!(native, frida);
}

async fn run_dns_resolve_once(use_native: bool) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    let config_path = write_config(
        &dir,
        if use_native {
            "native.json"
        } else {
            "frida.json"
        },
        backend_config(use_native),
    )
    .await;

    let (mut test_process, mut intproxy) = Application::RustDnsResolve
        .start_process(vec![("MIRRORD_REMOTE_DNS", "true")], Some(&config_path))
        .await;

    let mut nodes = Vec::new();
    let msg = intproxy.recv().await;
    let ClientMessage::GetAddrInfoRequestV2(GetAddrInfoRequestV2 { node, .. }) = msg else {
        panic!("invalid DNS message (native={use_native}): {msg:?}");
    };
    nodes.push(node.clone());

    intproxy
        .send(DaemonMessage::GetAddrInfoResponse(GetAddrInfoResponse(Ok(
            DnsLookup(vec![LookupRecord {
                name: node,
                ip: "93.184.216.34".parse::<IpAddr>().unwrap(),
            }]),
        ))))
        .await;

    let msg = intproxy.recv().await;
    let ClientMessage::GetAddrInfoRequestV2(GetAddrInfoRequestV2 { node, .. }) = msg else {
        panic!("invalid DNS message (native={use_native}): {msg:?}");
    };
    nodes.push(node);

    intproxy
        .send(DaemonMessage::GetAddrInfoResponse(GetAddrInfoResponse(
            Err(mirrord_protocol::ResponseError::DnsLookup(DnsLookupError {
                kind: NoRecordsFound(3),
            })),
        )))
        .await;

    test_process.wait_assert_success().await;
    test_process.assert_no_error_in_stderr().await;
    test_process.assert_no_error_in_stdout().await;
    nodes
}

/// Compares `getaddrinfo`/`freeaddrinfo` DNS hooks against Frida.
#[tokio::test]
async fn oracle_dns_resolve() {
    let _tracing = init_tracing();
    let frida = run_dns_resolve_once(false).await;
    let native = run_dns_resolve_once(true).await;
    assert_eq!(native, frida);
}

async fn run_fork_once(use_native: bool) {
    let dir = tempfile::tempdir().unwrap();
    let config_path = write_config(
        &dir,
        if use_native {
            "native.json"
        } else {
            "frida.json"
        },
        backend_config(use_native),
    )
    .await;

    let (mut test_process, mut intproxy) = Application::Fork
        .start_process(Default::default(), Some(&config_path))
        .await;

    intproxy
        .expect_file_open_with_whatever_options("/path/to/some/file", 1)
        .await;
    intproxy.expect_file_close(1).await;
    assert_eq!(intproxy.try_recv().await, None);

    test_process.wait_assert_success().await;
    test_process.assert_no_error_in_stderr().await;
    test_process.assert_no_error_in_stdout().await;
}

/// Verifies `fork` + child hooks work identically under Frida and native hooks.
#[tokio::test]
async fn oracle_fork() {
    let _tracing = init_tracing();
    run_fork_once(false).await;
    run_fork_once(true).await;
}

async fn run_go_read_once(go_version: GoVersion, use_native: bool) -> String {
    let dir = tempfile::tempdir().unwrap();
    let config_path = write_config(
        &dir,
        if use_native {
            "native.json"
        } else {
            "frida.json"
        },
        backend_config(use_native),
    )
    .await;

    let (mut test_process, mut intproxy) = Application::GoRead(go_version)
        .start_process(vec![("MIRRORD_FILE_MODE", "read")], Some(&config_path))
        .await;

    let fd = 1;
    intproxy
        .expect_file_open_for_reading("/app/test.txt", fd)
        .await;
    intproxy
        .consume_xstats_then_expect_file_read("Pineapples.", fd)
        .await;
    intproxy.expect_file_close(fd).await;

    signal::kill(
        Pid::from_raw(test_process.child.id().unwrap() as pid_t),
        Signal::SIGTERM,
    )
    .unwrap();

    test_process.wait_assert_success().await;
    test_process.assert_no_error_in_stderr().await;
    test_process.get_stdout().await
}

/// Compares Go runtime hooking (ELF `.symtab` + `replace_fast` on Linux; libSystem on macOS)
/// across supported Go versions against Frida.
#[rstest]
#[tokio::test]
async fn oracle_go_read(
    #[values(GoVersion::GO_1_25, GoVersion::GO_1_26, GoVersion::GO_1_27)] go_version: GoVersion,
) {
    let _tracing = init_tracing();
    let frida = run_go_read_once(go_version, false).await;
    let native = run_go_read_once(go_version, true).await;
    assert_eq!(native, frida);
}

#[cfg(target_os = "linux")]
async fn run_posix_spawn_once(use_native: bool) -> SocketAddr {
    let dir = tempfile::tempdir().unwrap();
    let config_path = write_config(
        &dir,
        if use_native {
            "native.json"
        } else {
            "frida.json"
        },
        backend_config(use_native),
    )
    .await;

    let (mut test_process, mut intproxy) = Application::PosixSpawnSharedSockets
        .start_process(Default::default(), Some(&config_path))
        .await;

    let (uid, peer) = intproxy.recv_tcp_connect().await;
    assert_eq!(peer, "1.1.1.1:4567".parse::<SocketAddr>().unwrap());
    intproxy
        .send_tcp_connect_ok(uid, 0, peer, "1.2.3.4:6000".parse().unwrap())
        .await;

    test_process.wait_assert_success().await;
    test_process.assert_no_error_in_stderr().await;
    test_process.assert_no_error_in_stdout().await;
    peer
}

/// Verifies `attach_probe` (`execve` in glibc `posix_spawn` `vfork` child) against Frida.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn oracle_posix_spawn_shared_sockets() {
    let _tracing = init_tracing();
    let frida = run_posix_spawn_once(false).await;
    let native = run_posix_spawn_once(true).await;
    assert_eq!(native, frida);
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
async fn run_dlopen_cgo_once(use_native: bool) -> mirrord_protocol::tcp::StealType {
    let dir = tempfile::tempdir().unwrap();
    let config_path = write_config(
        &dir,
        if use_native {
            "native.json"
        } else {
            "frida.json"
        },
        serde_json::json!({
            "feature": {
                "network": {
                    "incoming": {
                        "mode": "steal"
                    }
                }
            },
            "experimental": {
                "dlopen_cgo": true,
                "native_hooks": use_native
            }
        }),
    )
    .await;

    let (mut test_process, mut intproxy) = Application::DlopenCgo
        .start_process(vec![("MIRRORD_LOG", "mirrord=warn")], Some(&config_path))
        .await;

    let message = intproxy.recv().await;
    let steal_type = match message {
        ClientMessage::TcpSteal(LayerTcpSteal::PortSubscribe(steal_type)) => steal_type,
        other => panic!("unexpected message (native={use_native}): {other:?}"),
    };

    test_process
        .child
        .kill()
        .await
        .expect("failed to kill dlopen_cgo app");
    steal_type
}

/// Verifies runtime hooking in `dlopen_detour` for dynamically loaded Go `.so` against Frida.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[tokio::test]
async fn oracle_dlopen_cgo() {
    let _tracing = init_tracing();
    let frida = run_dlopen_cgo_once(false).await;
    let native = run_dlopen_cgo_once(true).await;
    assert_eq!(native, frida);
}

#[cfg(target_os = "linux")]
async fn run_node_stat_once(use_native: bool) {
    const FD: u64 = 1;
    let file = MetadataInternal {
        mode: 0o100644,
        size: 5,
        ..Default::default()
    };

    let dir = tempfile::tempdir().unwrap();
    let config_path = write_config(
        &dir,
        if use_native {
            "native.json"
        } else {
            "frida.json"
        },
        backend_config(use_native),
    )
    .await;

    let (mut test_process, mut intproxy) = Application::NodeStat
        .start_process(
            vec![
                ("MIRRORD_FILE_MODE", "localwithoverrides"),
                ("MIRRORD_FILE_READ_ONLY_PATTERN", "^/app/"),
            ],
            Some(&config_path),
        )
        .await;

    intproxy
        .expect_xstat_with_metadata(Some(std::path::PathBuf::from("/app/file")), None, file)
        .await;

    match intproxy.recv().await {
        ClientMessage::FileRequest(FileRequest::Xstat(XstatRequest {
            path: Some(path),
            fd: None,
            follow_symlink: false,
        })) => assert_eq!(path, std::path::Path::new("/app/link")),
        other => panic!("unexpected xstat message (native={use_native}): {other:?}"),
    }
    intproxy
        .send(DaemonMessage::File(FileResponse::Xstat(Ok(
            XstatResponse {
                metadata: MetadataInternal {
                    mode: 0o120777,
                    ..Default::default()
                },
            },
        ))))
        .await;

    intproxy.expect_file_open_for_reading("/app/file", FD).await;
    intproxy
        .expect_xstat_with_metadata(None, Some(FD), file)
        .await;
    intproxy.expect_file_close(FD).await;

    test_process.wait_assert_success().await;
    test_process.assert_no_error_in_stderr().await;
}

/// Verifies Node.js / libuv variadic `syscall(SYS_statx, ...)` hooks against Frida.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn oracle_node_stat() {
    let _tracing = init_tracing();
    run_node_stat_once(false).await;
    run_node_stat_once(true).await;
}

#[cfg(target_os = "macos")]
async fn run_macos_sip_once(use_native: bool) -> String {
    let dir = tempfile::tempdir().unwrap();
    let config_path = write_config(
        &dir,
        if use_native {
            "native.json"
        } else {
            "frida.json"
        },
        backend_config(use_native),
    )
    .await;

    let (mut test_process, mut intproxy) = Application::BashShebang
        .start_process(vec![], Some(&config_path))
        .await;

    intproxy
        .expect_file_open_for_reading("/etc/hostname", 1)
        .await;
    intproxy.expect_single_file_read("foobar\n", 1).await;

    match intproxy.recv().await {
        ClientMessage::FileRequest(FileRequest::Close(CloseFileRequest { fd })) => {
            assert_eq!(fd, 1);
        }
        other => panic!("unexpected close message (native={use_native}): {other:?}"),
    }

    assert_eq!(intproxy.try_recv().await, None);
    test_process.wait().await;
    test_process.assert_no_error_in_stdout().await;
    test_process.assert_no_error_in_stderr().await;
    test_process.get_stdout().await
}

/// Verifies macOS dyld shared cache hooking + SIP patching (`execve`/`posix_spawn`/`open`/`read`).
#[cfg(target_os = "macos")]
#[tokio::test]
async fn oracle_macos_sip_bash() {
    let _tracing = init_tracing();
    let frida = run_macos_sip_once(false).await;
    let native = run_macos_sip_once(true).await;
    assert_eq!(native, frida);
}

#[cfg(target_os = "macos")]
async fn run_macos_dns_sd_once(use_native: bool) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    let config_path = write_config(
        &dir,
        if use_native {
            "native.json"
        } else {
            "frida.json"
        },
        serde_json::json!({
            "feature": {
                "network": {
                    "dns": {
                        "enabled": true,
                        "filter": {
                            "remote": [".*\\.test$"]
                        }
                    }
                }
            },
            "experimental": {
                "native_hooks": use_native
            }
        }),
    )
    .await;

    let (mut test_process, mut intproxy) = Application::DnsSd
        .start_process(vec![("MIRRORD_REMOTE_DNS", "true")], Some(&config_path))
        .await;

    let lookups: [(&str, &[&str]); 5] = [
        ("remote.test", &["10.0.0.1"]),
        ("ex.test", &["10.0.0.2"]),
        ("standalone.test", &["10.0.0.3", "fd00::3"]),
        ("dispatch.test", &["10.0.0.4"]),
        ("missing.test", &[]),
    ];

    let mut nodes = Vec::with_capacity(lookups.len());
    for (expected_node, addresses) in lookups {
        let msg = intproxy.recv().await;
        let ClientMessage::GetAddrInfoRequestV2(GetAddrInfoRequestV2 { node, .. }) = msg else {
            panic!("invalid DNS-SD message (native={use_native}): {msg:?}");
        };
        assert_eq!(node, expected_node);
        nodes.push(node.clone());

        let response = if addresses.is_empty() {
            Err(mirrord_protocol::ResponseError::DnsLookup(DnsLookupError {
                kind: NoRecordsFound(3),
            }))
        } else {
            Ok(DnsLookup(
                addresses
                    .iter()
                    .map(|address| LookupRecord {
                        name: node.clone(),
                        ip: address.parse::<IpAddr>().unwrap(),
                    })
                    .collect(),
            ))
        };

        intproxy
            .send(DaemonMessage::GetAddrInfoResponse(GetAddrInfoResponse(
                response,
            )))
            .await;
    }

    assert_eq!(intproxy.try_recv().await, None);
    test_process.wait_assert_success().await;
    test_process.assert_no_error_in_stderr().await;
    test_process.assert_no_error_in_stdout().await;
    nodes
}

/// Verifies macOS `DNSService*` framework export hooking against Frida.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn oracle_macos_dns_sd() {
    let _tracing = init_tracing();
    let frida = run_macos_dns_sd_once(false).await;
    let native = run_macos_dns_sd_once(true).await;
    assert_eq!(native, frida);
}
