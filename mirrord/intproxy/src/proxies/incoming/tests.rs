use std::{net::SocketAddr, time::Duration};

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
    IncomingRequest, IncomingResponse, LayerId, PortSubscribe, PortSubscription, PortUnsubscribe,
    ProxyToLayerMessage,
};
use mirrord_protocol::{
    ClientMessage,
    tcp::{
        ChunkedRequest, ChunkedRequestBodyV1, ChunkedRequestStartV2, ChunkedResponse, DaemonTcp,
        HttpFilter, HttpMethodFilter, HttpRequestMetadata, IncomingTrafficTransportType,
        InternalHttpBodyFrame, InternalHttpBodyNew, InternalHttpRequest, LayerTcpSteal, StealType,
        TcpClose,
    },
};
use mirrord_protocol_io::Connection;
use mirrord_session_monitor_protocol::{CapturedRequestSummary, REPLAY_REQUESTS_ROUTE, ReplayRun};
use rstest::rstest;
use tokio::net::TcpListener;
use tower::ServiceExt;

use crate::{
    background_tasks::BackgroundTasks,
    main_tasks::{ConnectionRefresh, ProxyMessage, ToLayer},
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

/// After a reconnect, a subscription of a port reaches the new agent, even when the old agent
/// didn't answer an earlier subscription of the port and the earlier subscription's listener
/// closed before the subscriptions were restored.
#[tokio::test]
async fn subscription_released_during_reconnect_leaves_no_trace() {
    let steal_type = StealType::All(80);
    let subscribe = |port: u16| {
        IncomingRequest::PortSubscribe(PortSubscribe {
            listening_on: SocketAddr::from(([127, 0, 0, 1], port)).into(),
            subscription: PortSubscription::Steal(steal_type.clone()),
        })
    };
    let (conn, _, out) = Connection::dummy();
    let proxy = IncomingProxy::new(
        Duration::from_secs(3),
        LocalTlsSetup::from_config(Default::default()),
        MonitorTx::disabled(),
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
            subscribe(1111),
        ))
        .await;
    assert_eq!(
        out.next().await.unwrap(),
        ClientMessage::TcpSteal(LayerTcpSteal::PortSubscribe(steal_type.clone())),
    );
    proxy
        .send(IncomingProxyMessage::ConnectionRefresh(
            ConnectionRefresh::Start,
        ))
        .await;
    proxy
        .send(IncomingProxyMessage::LayerRequest(
            1,
            LayerId(0),
            IncomingRequest::PortUnsubscribe(PortUnsubscribe {
                port: 80,
                listening_on: SocketAddr::from(([127, 0, 0, 1], 1111)).into(),
            }),
        ))
        .await;
    proxy
        .send(IncomingProxyMessage::ConnectionRefresh(
            ConnectionRefresh::End(conn.tx_handle()),
        ))
        .await;
    proxy
        .send(IncomingProxyMessage::AgentProtocolVersion(
            mirrord_protocol::VERSION.clone(),
        ))
        .await;

    proxy
        .send(IncomingProxyMessage::LayerRequest(
            2,
            LayerId(0),
            subscribe(2222),
        ))
        .await;
    let message = tokio::time::timeout(Duration::from_secs(5), out.next())
        .await
        .expect("the new agent got no subscription")
        .unwrap();
    assert_eq!(
        message,
        ClientMessage::TcpSteal(LayerTcpSteal::PortSubscribe(steal_type)),
    );
}
