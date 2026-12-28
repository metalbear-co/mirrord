//! The pod's hostname is read from the pod once per process, as the Unix layer does: later
//! lookups reuse it, so a program that asks for its hostname again and again costs one round trip
//! to the cluster, not one per call.
//!
//! The layer's half runs in a fresh copy of this test binary, because the proxy connection and the
//! cached hostname are process-wide. The parent half plays the internal proxy, and counts the
//! `/etc/hostname` opens it serves.

use std::{
    net::{SocketAddr, TcpListener},
    path::Path,
    thread::JoinHandle,
    time::Duration,
};

use mirrord_config::{LayerConfig, MIRRORD_LAYER_INTPROXY_ADDR, config::ConfigContext};
use mirrord_intproxy_protocol::{
    LayerId, LayerToProxyMessage, LocalMessage, NewSessionRequest, ProcessInfo,
    ProxyToLayerMessage, codec,
};
use mirrord_layer_lib::{
    proxy_connection::{ProxyConnection, install_proxy_connection},
    setup::try_init_layer_setup,
};
use mirrord_protocol::{
    FileRequest, FileResponse,
    file::{OpenFileResponse, ReadFileResponse},
};
use winapi::um::sysinfoapi::ComputerNameDnsHostname;

use super::startup::{ISOLATED, spawn_isolated};
use crate::hooks::socket::hostname::get_hostname_for_name_type;

/// The pod's `/etc/hostname`, as the fake internal proxy serves it.
const POD_HOSTNAME: &str = "hostname-cache-test-pod";

/// How many times the layer's half looks the hostname up.
const LOOKUPS: usize = 8;

/// The remote descriptor the fake internal proxy hands out for `/etc/hostname`.
const HOSTNAME_FD: u64 = 1;

/// An internal proxy for one layer that serves `/etc/hostname`, and hands back how many times the
/// layer opened it once the layer disconnects.
fn counting_intproxy() -> (String, JoinHandle<usize>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("address").to_string();
    let intproxy = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("the layer connects");
        let (mut to_layer, mut from_layer) = codec::make_sync_framed::<
            LocalMessage<ProxyToLayerMessage>,
            LocalMessage<LayerToProxyMessage>,
        >(stream)
        .expect("frame the connection");

        let mut hostname_opens = 0;
        // Until the layer's half exits and its end of the connection closes.
        while let Ok(Some(LocalMessage { message_id, inner })) = from_layer.receive() {
            let response = match inner {
                LayerToProxyMessage::NewSession(_) => ProxyToLayerMessage::NewSession(LayerId(0)),
                LayerToProxyMessage::File(FileRequest::Open(open)) => {
                    assert_eq!(
                        open.path,
                        Path::new("/etc/hostname"),
                        "a DNS hostname lookup opens only the hostname file"
                    );
                    hostname_opens += 1;
                    ProxyToLayerMessage::File(FileResponse::Open(Ok(OpenFileResponse {
                        fd: HOSTNAME_FD,
                    })))
                }
                LayerToProxyMessage::File(FileRequest::Read(_)) => {
                    ProxyToLayerMessage::File(FileResponse::Read(Ok(ReadFileResponse {
                        bytes: format!("{POD_HOSTNAME}\n").into_bytes().into(),
                        read_amount: (POD_HOSTNAME.len() + 1) as u64,
                    })))
                }
                // A close has no response.
                LayerToProxyMessage::File(FileRequest::Close(_)) => continue,
                other => panic!("the hostname lookup sent {other:?}"),
            };
            to_layer
                .send(&LocalMessage {
                    message_id,
                    inner: response,
                })
                .expect("answer the layer");
            to_layer.flush().expect("answer the layer");
        }
        hostname_opens
    });
    (address, intproxy)
}

/// Repeated hostname lookups read `/etc/hostname` from the pod once, and every one of them gets
/// the pod's name.
#[test]
fn the_pod_hostname_is_read_from_the_pod_once() {
    let (intproxy_address, intproxy) = counting_intproxy();
    let child = spawn_isolated(
        "tests::hostname::isolated_hostname_lookups",
        &[(MIRRORD_LAYER_INTPROXY_ADDR, intproxy_address)],
    );

    let output = child.wait_with_output().expect("child");
    assert!(
        output.status.success(),
        "the layer's half passed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let hostname_opens = intproxy
        .join()
        .expect("the internal proxy served the layer");

    assert_eq!(
        hostname_opens, 1,
        "the first of {LOOKUPS} lookups reads the pod's hostname, and the rest reuse it"
    );
}

#[test]
#[ignore = "the layer's half of the_pod_hostname_is_read_from_the_pod_once"]
fn isolated_hostname_lookups() {
    assert!(
        std::env::var_os(ISOLATED).is_some(),
        "runs only in the copy `spawn_isolated` starts"
    );
    let config =
        LayerConfig::resolve(&mut ConfigContext::default()).expect("the default config resolves");
    try_init_layer_setup(config, false).expect("the default config sets the layer up");
    let intproxy_address: SocketAddr = std::env::var(MIRRORD_LAYER_INTPROXY_ADDR)
        .expect("the parent half names its internal proxy")
        .parse()
        .expect("a socket address");
    let session = NewSessionRequest {
        parent_layer: None,
        process_info: ProcessInfo {
            pid: std::process::id() as _,
            parent_pid: 0,
            name: "hostname-test".to_owned(),
            cmdline: Vec::new(),
            loaded: true,
        },
    };
    let connection = ProxyConnection::new(intproxy_address, session, Duration::from_secs(10))
        .expect("connect to the parent half");
    install_proxy_connection(connection).expect("the first connection of this process");

    for _ in 0..LOOKUPS {
        let hostname = get_hostname_for_name_type(ComputerNameDnsHostname)
            .expect("the lookup succeeds")
            .expect("the hostname feature is on by default");
        assert_eq!(hostname, POD_HOSTNAME, "every lookup gets the pod's name");
    }
}
