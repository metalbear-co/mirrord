use std::{net::SocketAddr, ops::Not, time::Duration};

use bytes::Bytes;
use futures::FutureExt;
use http_body_util::{BodyExt, StreamBody, combinators::BoxBody};
use hyper::{
    Method, Request, Response, StatusCode, Version,
    body::{Frame, Incoming},
    service::Service,
};
use hyper_util::rt::TokioIo;
use mirrord_intproxy_protocol::{
    IncomingRequest, IncomingResponse, LayerId, PortSubscribe, PortSubscription,
    ProxyToLayerMessage,
};
use mirrord_protocol::{
    ClientMessage, ConnectionId, Port,
    tcp::{
        ChunkedRequest, ChunkedRequestBodyV1, ChunkedRequestStartV2, ChunkedResponse, DaemonTcp,
        HttpFilter, HttpMethodFilter, HttpRequestMetadata, IncomingTrafficTransportType,
        InternalHttpBodyFrame, InternalHttpBodyNew, InternalHttpRequest, LayerTcp, LayerTcpSteal,
        MirrorType, StealType, TcpClose,
    },
};
use mirrord_protocol_io::{Client, Connection, ConnectionOutput};
use mirrord_session_monitor_protocol::{CapturedRequestSummary, REPLAY_REQUESTS_ROUTE, ReplayRun};
use rstest::rstest;
use tokio::net::TcpListener;
use tower::ServiceExt;

use crate::{
    background_tasks::{BackgroundTasks, TaskSender},
    main_tasks::{ProxyMessage, ToLayer},
    proxies::incoming::{
        IncomingProxy, IncomingProxyError, IncomingProxyMessage, tls::LocalTlsSetup,
    },
    session_monitor::{MonitorEvent, MonitorTx, api::test_router},
};

/// Dummy service mocking a server sent events HTTP server.
///
/// Responds with an endless stream of `hello there\n` body frames.
struct SseService;

impl Service<Request<Incoming>> for SseService {
    type Error = hyper::Error;
    type Response = Response<BoxBody<Bytes, hyper::Error>>;
    type Future = std::future::Ready<hyper::Result<Response<BoxBody<Bytes, hyper::Error>>>>;

    fn call(&self, _req: Request<Incoming>) -> Self::Future {
        let body = futures::stream::unfold((), |()| async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            Some((Ok(Frame::data(Bytes::from_static(b"hello there\n"))), ()))
        });
        std::future::ready(Ok(Response::new(BoxBody::new(StreamBody::new(body)))))
    }
}

/// Verifies that [`IncomingProxy`] terminates in progress stolen HTTP requests,
/// when the remote counterpart was closed by the client.
#[rstest]
#[case::unfiltered(StealType::All(80))]
#[case::filtered(StealType::FilteredHttpEx(80, HttpFilter::Method(HttpMethodFilter::Get)))]
#[tokio::test]
async fn http_request_terminates_on_remote_close(#[case] steal_type: StealType) {
    let local_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local_addr = local_listener.local_addr().unwrap();

    let (conn, _, out) = Connection::dummy();
    let (monitor_tx, mut monitor_rx) = tokio::sync::broadcast::channel(8);
    let proxy = IncomingProxy::new(
        Duration::from_secs(3),
        LocalTlsSetup::from_config(Default::default()),
        MonitorTx::from_sender(monitor_tx),
        false,
    );
    let mut background_tasks: BackgroundTasks<(), ProxyMessage, IncomingProxyError> =
        BackgroundTasks::new(conn.tx_handle());

    let proxy = background_tasks.register(proxy, (), 8);

    proxy
        .send(IncomingProxyMessage::AgentProtocolVersion(
            mirrord_protocol::VERSION.clone(),
        ))
        .await;

    // Make port subscription.
    proxy
        .send(IncomingProxyMessage::LayerRequest(
            0,
            LayerId(0),
            IncomingRequest::PortSubscribe(PortSubscribe {
                listening_on: local_addr.into(),
                subscription: PortSubscription::Steal(steal_type.clone()),
            }),
        ))
        .await;
    assert_eq!(
        out.next().await.unwrap(),
        ClientMessage::TcpSteal(LayerTcpSteal::PortSubscribe(steal_type)),
    );
    assert!(matches!(
        monitor_rx.recv().await.unwrap(),
        MonitorEvent::PortSubscription {
            port: 80,
            ref mode,
            hit_count: Some(0),
        } if mode == "steal"
    ));
    proxy
        .send(IncomingProxyMessage::AgentSteal(
            DaemonTcp::SubscribeResult(Ok(80)),
        ))
        .await;
    assert_eq!(
        background_tasks.next().await.unwrap().1.unwrap_message(),
        ProxyMessage::ToLayer(ToLayer {
            message_id: 0,
            layer_id: LayerId(0),
            message: ProxyToLayerMessage::Incoming(IncomingResponse::PortSubscribe(Ok(())))
        }),
    );

    // Start local server sent events server.
    let local_server_task = tokio::spawn(async move {
        let (conn, _) = local_listener.accept().await.unwrap();
        let conn = hyper::server::conn::http1::Builder::new()
            .serve_connection(TokioIo::new(conn), SseService);
        tokio::select! {
            _ = local_listener.accept() => panic!("expected only one connection"),
            res = conn => if res.is_ok() {
                panic!("connection should fail");
            }
        }
    });

    // Start the request.
    proxy
        .send(IncomingProxyMessage::AgentSteal(
            DaemonTcp::HttpRequestChunked(ChunkedRequest::StartV2(ChunkedRequestStartV2 {
                connection_id: 0,
                request_id: 0,
                metadata: HttpRequestMetadata::V1 {
                    source: "127.0.0.1:55555".parse().unwrap(),
                    destination: "127.0.0.1:80".parse().unwrap(),
                },
                transport: IncomingTrafficTransportType::Tcp,
                request: InternalHttpRequest {
                    method: Method::GET,
                    uri: "http://127.0.0.1:80/hello/there".parse().unwrap(),
                    version: Version::HTTP_11,
                    headers: Default::default(),
                    body: InternalHttpBodyNew {
                        frames: Default::default(),
                        is_last: false,
                    },
                },
            })),
        ))
        .await;
    assert!(matches!(
        monitor_rx.recv().await.unwrap(),
        MonitorEvent::IncomingRequest { .. }
    ));
    assert!(matches!(
        monitor_rx.recv().await.unwrap(),
        MonitorEvent::PortSubscription {
            port: 80,
            ref mode,
            hit_count: Some(1),
        } if mode == "steal"
    ));

    // In the background, consume HTTP response messages produced by the intproxy.
    // This ensures that the intproxy does not choke.
    let receive_frames = tokio::spawn(async move {
        let message = out.next().await.unwrap();
        match message {
            ClientMessage::TcpSteal(LayerTcpSteal::HttpResponseChunked(
                ChunkedResponse::Start(response),
            )) => {
                assert_eq!(response.connection_id, 0);
                assert_eq!(response.request_id, 0);
            }
            other => panic!("unexpected message: {other:?}"),
        }
        loop {
            assert_eq!(
                out.next().await.unwrap(),
                ClientMessage::TcpSteal(LayerTcpSteal::HttpResponseChunked(ChunkedResponse::Body(
                    ChunkedRequestBodyV1 {
                        is_last: false,
                        connection_id: 0,
                        request_id: 0,
                        frames: vec![InternalHttpBodyFrame::Data("hello there\n".into())]
                    }
                ))),
            )
        }
    });

    // After a while, simulate terminating the connection from the client side.
    tokio::time::sleep(Duration::from_millis(500)).await;
    proxy
        .send(IncomingProxyMessage::AgentSteal(DaemonTcp::Close(
            TcpClose { connection_id: 0 },
        )))
        .await;

    // Expect the local server to be notified.
    tokio::time::timeout(Duration::from_millis(250), local_server_task)
        .await
        .unwrap()
        .unwrap();

    if let Some(Err(error)) = receive_frames.now_or_never() {
        panic!("{error}");
    }
}

/// Verifies that a request that [`IncomingProxy`] steals is kept in the session's replay store,
/// that a health probe isn't, and that a replay reaches the local application where the port
/// subscription says that it listens.
#[tokio::test]
async fn stolen_request_is_kept_for_replay() {
    let local_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local_addr = local_listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (conn, _) = local_listener.accept().await.unwrap();
            tokio::spawn(hyper::server::conn::http1::Builder::new().serve_connection(
                TokioIo::new(conn),
                hyper::service::service_fn(|_| async {
                    Ok::<_, std::convert::Infallible>(Response::new(http_body_util::Full::new(
                        Bytes::from_static(b"hi"),
                    )))
                }),
            ));
        }
    });

    let (conn, _, out) = Connection::dummy();
    let (monitor_tx, _monitor_rx) = tokio::sync::broadcast::channel(64);
    let monitor_tx = MonitorTx::from_sender(monitor_tx);
    let proxy = IncomingProxy::new(
        Duration::from_secs(3),
        LocalTlsSetup::from_config(Default::default()),
        monitor_tx.clone(),
        false,
    );
    let mut background_tasks: BackgroundTasks<(), ProxyMessage, IncomingProxyError> =
        BackgroundTasks::new(conn.tx_handle());
    let proxy = background_tasks.register(proxy, (), 8);

    proxy
        .send(IncomingProxyMessage::AgentProtocolVersion(
            mirrord_protocol::VERSION.clone(),
        ))
        .await;
    proxy
        .send(IncomingProxyMessage::LayerRequest(
            0,
            LayerId(0),
            IncomingRequest::PortSubscribe(PortSubscribe {
                listening_on: local_addr.into(),
                subscription: PortSubscription::Steal(StealType::All(80)),
            }),
        ))
        .await;
    out.next().await.unwrap();
    proxy
        .send(IncomingProxyMessage::AgentSteal(
            DaemonTcp::SubscribeResult(Ok(80)),
        ))
        .await;
    background_tasks.next().await.unwrap();

    for (request_id, user_agent) in [(0, "curl/8.7.1"), (1, "kube-probe/1.30")] {
        let mut headers = hyper::HeaderMap::new();
        headers.insert(
            hyper::header::USER_AGENT,
            hyper::header::HeaderValue::from_static(user_agent),
        );
        proxy
            .send(IncomingProxyMessage::AgentSteal(
                DaemonTcp::HttpRequestChunked(ChunkedRequest::StartV2(ChunkedRequestStartV2 {
                    connection_id: request_id,
                    request_id: 0,
                    metadata: HttpRequestMetadata::V1 {
                        source: "127.0.0.1:55555".parse().unwrap(),
                        destination: "127.0.0.1:80".parse().unwrap(),
                    },
                    transport: IncomingTrafficTransportType::Tcp,
                    request: InternalHttpRequest {
                        method: Method::GET,
                        uri: "http://127.0.0.1:80/hello".parse().unwrap(),
                        version: Version::HTTP_11,
                        headers,
                        body: InternalHttpBodyNew {
                            frames: Default::default(),
                            is_last: true,
                        },
                    },
                })),
            ))
            .await;
    }
    // Both requests were handled once the local application answered both.
    let mut responses = 0;
    let both_answered = async {
        while responses < 2 {
            if matches!(
                out.next().await.unwrap(),
                ClientMessage::TcpSteal(
                    LayerTcpSteal::HttpResponse(..)
                        | LayerTcpSteal::HttpResponseFramed(..)
                        | LayerTcpSteal::HttpResponseChunked(ChunkedResponse::Start(..))
                )
            ) {
                responses += 1;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), both_answered)
        .await
        .expect("the local application answers both requests");
    tokio::spawn(async move {
        loop {
            out.next().await;
        }
    });

    let api = test_router(monitor_tx);
    let list = call_api(&api, Method::GET, REPLAY_REQUESTS_ROUTE).await;
    let [summary]: [CapturedRequestSummary; 1] =
        serde_json::from_slice::<Vec<CapturedRequestSummary>>(&list)
            .unwrap()
            .try_into()
            .expect("only the request that isn't a probe is kept");
    assert_eq!(summary.path, "/hello");

    let uri = format!("{REPLAY_REQUESTS_ROUTE}/{}/replay", summary.id);
    let run = call_api(&api, Method::POST, &uri).await;
    let run: ReplayRun = serde_json::from_slice(&run).unwrap();
    assert_eq!(run.response.status, 200);
    assert_eq!(run.body.text, "hi");
}

async fn call_api(api: &axum::Router, method: Method, uri: &str) -> Bytes {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .body(axum::body::Body::empty())
        .unwrap();
    let response = api.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.into_body().collect().await.unwrap().to_bytes()
}

/// Starts an [`IncomingProxy`] with a `Mirror` subscription of port 80 for a local HTTP server
/// that answers `hi`, as a shared session in `mirror` mode has.
async fn proxy_with_mirror_subscription(
    accepts_share_traffic: bool,
    monitor_tx: MonitorTx,
) -> (
    TaskSender<IncomingProxy>,
    BackgroundTasks<(), ProxyMessage, IncomingProxyError>,
    ConnectionOutput<Client>,
    SocketAddr,
) {
    let local_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local_addr = local_listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (conn, _) = local_listener.accept().await.unwrap();
            tokio::spawn(hyper::server::conn::http1::Builder::new().serve_connection(
                TokioIo::new(conn),
                hyper::service::service_fn(|_| async {
                    Ok::<_, std::convert::Infallible>(Response::new(http_body_util::Full::new(
                        Bytes::from_static(b"hi"),
                    )))
                }),
            ));
        }
    });

    let (conn, _, out) = Connection::dummy();
    let proxy = IncomingProxy::new(
        Duration::from_secs(3),
        LocalTlsSetup::from_config(Default::default()),
        monitor_tx,
        accepts_share_traffic,
    );
    let mut background_tasks: BackgroundTasks<(), ProxyMessage, IncomingProxyError> =
        BackgroundTasks::new(conn.tx_handle());
    let proxy = background_tasks.register(proxy, (), 8);

    proxy
        .send(IncomingProxyMessage::AgentProtocolVersion(
            mirrord_protocol::VERSION.clone(),
        ))
        .await;
    proxy
        .send(IncomingProxyMessage::LayerRequest(
            0,
            LayerId(0),
            IncomingRequest::PortSubscribe(PortSubscribe {
                listening_on: local_addr.into(),
                subscription: PortSubscription::Mirror(MirrorType::All(80)),
            }),
        ))
        .await;
    assert_eq!(
        out.next().await.unwrap(),
        ClientMessage::Tcp(LayerTcp::PortSubscribe(80)),
    );
    proxy
        .send(IncomingProxyMessage::AgentMirror(
            DaemonTcp::SubscribeResult(Ok(80)),
        ))
        .await;
    background_tasks.next().await.unwrap();

    (proxy, background_tasks, out, local_addr)
}

/// A request the agent or the operator sends for `port`, on connection `connection_id`.
fn http_request(connection_id: ConnectionId, port: Port) -> DaemonTcp {
    DaemonTcp::HttpRequestChunked(ChunkedRequest::StartV2(ChunkedRequestStartV2 {
        connection_id,
        request_id: 0,
        metadata: HttpRequestMetadata::V1 {
            source: "127.0.0.1:55555".parse().unwrap(),
            destination: SocketAddr::from(([127, 0, 0, 1], port)),
        },
        transport: IncomingTrafficTransportType::Tcp,
        request: InternalHttpRequest {
            method: Method::GET,
            uri: format!("http://127.0.0.1:{port}/hello").parse().unwrap(),
            version: Version::HTTP_11,
            headers: Default::default(),
            body: InternalHttpBodyNew {
                frames: Default::default(),
                is_last: true,
            },
        },
    }))
}

/// The operator delivers a share-link request on the steal channel, whatever the session's mode.
/// In a shared `mirror` session the visitor must get the local application's answer, and the
/// application must still never answer the traffic it only mirrors. Without `share`, a mirror
/// session answers nothing, so it keeps refusing steal-channel requests.
#[rstest]
#[case::shared(true, 200, "hi")]
#[case::not_shared(false, 502, "port no longer subscribed with an HTTP filter")]
#[tokio::test]
async fn shared_mirror_session_answers_only_injected_requests(
    #[case] accepts_share_traffic: bool,
    #[case] status: u16,
    #[case] body: &str,
) {
    let (proxy, _background_tasks, out, _) =
        proxy_with_mirror_subscription(accepts_share_traffic, MonitorTx::disabled()).await;

    proxy
        .send(IncomingProxyMessage::AgentMirror(http_request(0, 80)))
        .await;
    proxy
        .send(IncomingProxyMessage::AgentSteal(http_request(1, 80)))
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
    let response = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match out.next().await.unwrap() {
                ClientMessage::TcpSteal(LayerTcpSteal::HttpResponse(response)) => {
                    break response.map_body(|body| body.to_vec());
                }
                ClientMessage::TcpSteal(LayerTcpSteal::HttpResponseFramed(response)) => {
                    break response.map_body(|body| data(&mut body.0.into_iter()));
                }
                ClientMessage::TcpSteal(LayerTcpSteal::HttpResponseChunked(
                    ChunkedResponse::Start(response),
                )) => {
                    let mut response = response.map_body(|frames| data(&mut frames.into_iter()));
                    while let ClientMessage::TcpSteal(LayerTcpSteal::HttpResponseChunked(
                        ChunkedResponse::Body(chunk),
                    )) = out.next().await.unwrap()
                    {
                        let is_last = chunk.is_last;
                        let chunk = data(&mut chunk.frames.into_iter());
                        response.internal_response.body.extend(chunk);
                        if is_last {
                            break;
                        }
                    }
                    break response;
                }
                ClientMessage::Tcp(..) => {}
                other => panic!("unexpected message: {other:?}"),
            }
        }
    })
    .await
    .expect("the steal-channel request is answered");

    assert_eq!(
        response.connection_id, 1,
        "only the steal-channel request is answered"
    );
    assert_eq!(response.internal_response.status.as_u16(), status);
    let response_body = String::from_utf8(response.internal_response.body).unwrap();
    assert!(response_body.contains(body), "{response_body}");
}

/// A visitor of a shared session who asks for a port the application doesn't listen on gets a
/// 502 that names the ports it does listen on, so a wrong port is told apart from an
/// application that isn't up yet. Anyone the share domain lets in reads that page, so it names
/// the port numbers only, never the addresses the application listens on.
#[tokio::test]
async fn shared_session_names_the_listening_ports_for_an_unknown_port() {
    let (proxy, _background_tasks, out, local_addr) =
        proxy_with_mirror_subscription(true, MonitorTx::disabled()).await;

    proxy
        .send(IncomingProxyMessage::AgentSteal(http_request(0, 81)))
        .await;

    let response = match out.next().await.unwrap() {
        ClientMessage::TcpSteal(LayerTcpSteal::HttpResponse(response)) => response,
        other => panic!("unexpected message: {other:?}"),
    };
    assert_eq!(response.internal_response.status, StatusCode::BAD_GATEWAY);
    let body = String::from_utf8(response.internal_response.body.to_vec()).unwrap();
    assert!(
        body.trim_end()
            .ends_with("the application isn't listening on port 81; it listens on 80"),
        "{body}"
    );
    assert!(
        body.contains(&local_addr.ip().to_string()).not()
            && body.contains(&local_addr.port().to_string()).not(),
        "{body}"
    );
}

/// The session monitor replaces a port's mode with the mode of its latest hit, and the replay
/// store lists each request with one. A share-link visitor arrives on the steal channel, but a
/// shared `mirror` session must still show its port, and the visitor's request, as `mirror`, or
/// the session looks as if it stole the target's traffic.
#[tokio::test]
async fn share_visitor_keeps_the_mirror_mode_in_the_session_monitor() {
    let (monitor_tx, mut monitor_rx) = tokio::sync::broadcast::channel(64);
    let monitor_tx = MonitorTx::from_sender(monitor_tx);
    let (proxy, _background_tasks, out, _) =
        proxy_with_mirror_subscription(true, monitor_tx.clone()).await;

    proxy
        .send(IncomingProxyMessage::AgentSteal(http_request(0, 80)))
        .await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while matches!(
            out.next().await.unwrap(),
            ClientMessage::TcpSteal(
                LayerTcpSteal::HttpResponse(..)
                    | LayerTcpSteal::HttpResponseFramed(..)
                    | LayerTcpSteal::HttpResponseChunked(ChunkedResponse::Start(..))
            )
        )
        .not()
        {}
    })
    .await
    .expect("the visitor is answered");

    let mut hits = Vec::new();
    while let Ok(event) = monitor_rx.try_recv() {
        if let MonitorEvent::PortSubscription {
            port: 80,
            mode,
            hit_count: Some(hit_count),
        } = event
            && hit_count > 0
        {
            hits.push(mode);
        }
    }
    assert_eq!(hits, ["mirror"]);

    let list = call_api(&test_router(monitor_tx), Method::GET, REPLAY_REQUESTS_ROUTE).await;
    let [summary]: [CapturedRequestSummary; 1] =
        serde_json::from_slice::<Vec<CapturedRequestSummary>>(&list)
            .unwrap()
            .try_into()
            .expect("the visitor's request is kept");
    assert_eq!(summary.mode, "mirror");
}
