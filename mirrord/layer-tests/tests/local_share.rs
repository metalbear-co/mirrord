#![cfg(target_os = "linux")]

use std::{io::Write, net::SocketAddr, ops::Not, time::Duration};

use http::{HeaderMap, HeaderValue, Method, Version, header};
use mirrord_config::{
    LayerConfig, LayerFileConfig,
    config::{ConfigContext, MirrordConfig},
};
use mirrord_layer_tests::*;
use mirrord_protocol::{
    ClientMessage, DaemonMessage,
    tcp::{
        ChunkedRequest, ChunkedRequestStartV2, ChunkedResponse, DaemonTcp, HttpRequestMetadata,
        IncomingTrafficTransportType, InternalHttpBodyFrame, InternalHttpBodyNew,
        InternalHttpRequest, LayerTcp, LayerTcpSteal,
    },
};

/// The order of `feature.network.incoming.ports`, which picks the port the link opens, survives
/// `verify-config --resolved`, saving its output as a config file and loading it again, and the
/// internal handoff to the layer.
#[tokio::test]
async fn local_share_resolved_config_keeps_port_order() {
    let scenario = tempfile::TempDir::new().unwrap();
    let tmpdir = scenario.path().to_str().unwrap();
    let mut file = tempfile::NamedTempFile::with_suffix(".toml").unwrap();
    file.write_all(
        b"target = 'pod/mock-target'\nshare = true\n[feature.network.incoming]\nmode = 'steal'\nports = [9000, 8080]\n",
    )
    .unwrap();
    let mut context = ConfigContext::default().strict_env(true);
    let config = LayerFileConfig::from_path(file.path(), &mut context)
        .unwrap()
        .generate_config(&mut context)
        .unwrap();
    assert!(config.share);
    assert_eq!(
        config.feature.network.incoming.ports,
        Some(vec![9000, 8080])
    );
    let output =
        mirrord_command::resolve_tokio_command(mirrord_test_utils::runfile_program("cli/mirrord"))
            .env("TMPDIR", tmpdir)
            .args(["verify-config", "--resolved"])
            .arg(file.path())
            .output()
            .await
            .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let verified: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        verified.get("type").and_then(serde_json::Value::as_str),
        Some("Success"),
        "{verified}"
    );
    let resolved = verified.get("resolved_config").unwrap();
    assert_eq!(
        resolved.pointer("/feature/network/incoming/ports"),
        Some(&serde_json::json!([9000, 8080])),
        "{verified}"
    );
    let mut saved = tempfile::NamedTempFile::with_suffix(".json").unwrap();
    serde_json::to_writer(&mut saved, resolved).unwrap();
    let reloaded = LayerFileConfig::from_path(saved.path(), &mut context)
        .unwrap()
        .generate_config(&mut context)
        .unwrap();
    assert!(reloaded.share);
    assert_eq!(
        reloaded.feature.network.incoming.ports,
        Some(vec![9000, 8080])
    );
    // Internal handoffs must retain generated metadata rather than project file settings.
    let handed_off = LayerConfig::decode(&reloaded.encode().unwrap()).unwrap();
    assert_eq!(
        handed_off.feature.network.incoming.ports,
        Some(vec![9000, 8080])
    );
    assert_eq!(handed_off.key, reloaded.key);
}

/// `mirrord exec --share` refuses a config that a shared session can't use before it starts
/// anything, and prints the reason as it is, without the generic config error around it.
#[rstest::rstest]
#[case::copy_target(
    "[feature]\ncopy_target = true\n[feature.network]\nincoming = 'steal'\n",
    "Share links aren't supported with copy_target yet."
)]
#[tokio::test]
async fn local_share_exec_rejects_unsupported_config(
    #[case] contents: &str,
    #[case] message: &str,
) {
    let scenario = tempfile::TempDir::new().unwrap();
    let tmpdir = scenario.path().to_str().unwrap();
    let mut config = tempfile::NamedTempFile::with_suffix(".toml").unwrap();
    config.write_all(contents.as_bytes()).unwrap();
    let output =
        mirrord_command::resolve_tokio_command(mirrord_test_utils::runfile_program("cli/mirrord"))
            .env("TMPDIR", tmpdir)
            .args([
                "exec",
                "--share",
                "--disable-version-check",
                "--config-file",
            ])
            .arg(config.path())
            .args(["--", "true"])
            .output()
            .await
            .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success().not(), "{stderr}");
    assert!(stderr.contains(message), "{stderr}");
    assert!(
        stderr.contains("Failed to verify mirrord config").not()
            && stderr.contains("Conflicting configuration").not(),
        "{stderr}"
    );
}

/// Sends the request the operator injects for a share-link visitor of `port` on the steal
/// channel, and returns the status and body of the response the intproxy sends back.
///
/// The agent never hears of a listener in incoming mode `off`, so any port subscription that
/// reaches it before the response fails the test.
async fn send_share_visitor(
    intproxy: &mut TestIntProxy,
    connection_id: u64,
    port: u16,
) -> (u16, String) {
    intproxy
        .send(DaemonMessage::TcpSteal(DaemonTcp::HttpRequestChunked(
            ChunkedRequest::StartV2(ChunkedRequestStartV2 {
                connection_id,
                request_id: 0,
                metadata: HttpRequestMetadata::V1 {
                    source: "10.0.0.1:55555".parse().unwrap(),
                    destination: SocketAddr::from(([10, 0, 0, 2], port)),
                },
                transport: IncomingTrafficTransportType::Tcp,
                request: InternalHttpRequest {
                    method: Method::GET,
                    uri: "/".parse().unwrap(),
                    version: Version::HTTP_11,
                    headers: HeaderMap::from_iter([(
                        header::HOST,
                        HeaderValue::from_static("share.example.com"),
                    )]),
                    body: InternalHttpBodyNew {
                        frames: Default::default(),
                        is_last: true,
                    },
                },
            }),
        )))
        .await;

    let data = |frames: &mut dyn Iterator<Item = InternalHttpBodyFrame>| -> Vec<u8> {
        frames
            .filter_map(|frame| match frame {
                InternalHttpBodyFrame::Data(data) => Some(data.to_vec()),
                InternalHttpBodyFrame::Trailers(..) => None,
            })
            .flatten()
            .collect()
    };
    let (status, body) = loop {
        match intproxy.recv().await {
            ClientMessage::TcpSteal(LayerTcpSteal::HttpResponse(response)) => {
                break (
                    response.internal_response.status,
                    response.internal_response.body.to_vec(),
                );
            }
            ClientMessage::TcpSteal(LayerTcpSteal::HttpResponseFramed(response)) => {
                break (
                    response.internal_response.status,
                    data(&mut response.internal_response.body.0.into_iter()),
                );
            }
            ClientMessage::TcpSteal(LayerTcpSteal::HttpResponseChunked(
                ChunkedResponse::Start(response),
            )) => {
                let mut body = data(&mut response.internal_response.body.into_iter());
                while let ClientMessage::TcpSteal(LayerTcpSteal::HttpResponseChunked(
                    ChunkedResponse::Body(chunk),
                )) = intproxy.recv().await
                {
                    let is_last = chunk.is_last;
                    body.extend(data(&mut chunk.frames.into_iter()));
                    if is_last {
                        break;
                    }
                }
                break (response.internal_response.status, body);
            }
            message @ (ClientMessage::Tcp(LayerTcp::PortSubscribe(..))
            | ClientMessage::TcpSteal(LayerTcpSteal::PortSubscribe(..))) => {
                panic!("the agent got a port subscription: {message:?}")
            }
            _ => {}
        }
    };

    (status.as_u16(), String::from_utf8(body).unwrap())
}

/// A share-link request that the operator injects on the steal channel reaches the application
/// of a shared session that doesn't steal, on the port the application's listener subscribed
/// (after `port_mapping`), and gets the application's response; a request for a port the
/// application doesn't listen on gets a 502 that names the ports it listens on. In mode `off`
/// the agent never hears of the listener.
#[rstest::rstest]
#[case::mirror("mirror", None)]
#[case::off("off", None)]
#[case::off_with_port_mapping("off", Some(9999))]
#[tokio::test]
async fn local_share_delivers_injected_visitors_to_the_application(
    #[case] mode: &str,
    #[case] remote_port: Option<u16>,
) {
    let application = Application::GoHTTP(GoVersion::GO_1_27);
    let local_port = application.get_app_port();
    let port = remote_port.unwrap_or(local_port);
    let port_mapping: Vec<[u16; 2]> = remote_port
        .map(|remote_port| [local_port, remote_port])
        .into_iter()
        .collect();
    let config = serde_json::json!({
        "share": true,
        "feature": {
            "network": { "incoming": { "mode": mode, "port_mapping": port_mapping } },
            "fs": "local",
        },
    });
    let mut config_file = tempfile::NamedTempFile::with_suffix(".json").unwrap();
    config_file
        .write_all(serde_json::to_string(&config).unwrap().as_bytes())
        .unwrap();

    let (mut test_process, mut intproxy) = application
        .start_process(vec![], Some(config_file.path()))
        .await;

    if mode == "mirror" {
        assert_eq!(
            intproxy.recv().await,
            ClientMessage::Tcp(LayerTcp::PortSubscribe(port))
        );
        intproxy
            .send(DaemonMessage::Tcp(DaemonTcp::SubscribeResult(Ok(port))))
            .await;
    }

    // A share-only subscription never reaches the agent, which this test plays, so the test
    // can't wait for it. It retries the visitor until the application listens, as a visitor
    // reloading the page would.
    let mut connection_id = 0;
    let (status, body) = loop {
        let (status, body) = send_share_visitor(&mut intproxy, connection_id, port).await;
        connection_id += 1;
        if status == 502 && body.contains("it listens on no port") && connection_id < 100 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        }
        break (status, body);
    };
    assert_eq!((status, body.as_str()), (200, "GET"));

    let (status, body) = send_share_visitor(&mut intproxy, connection_id, port + 1).await;
    assert_eq!(status, 502, "{body}");
    assert!(
        body.trim_end().ends_with(&format!(
            "the application isn't listening on port {}; it listens on {port}",
            port + 1
        )),
        "{body}"
    );

    test_process.child.kill().await.unwrap();
}
