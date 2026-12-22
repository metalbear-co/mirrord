//!
//! External proxy to pipe communication from intproxy to agent
//!
//! ```text
//!                    ┌────────────────┐
//!                k8s │ mirrord agent  │
//!                    └─────┬────▲─────┘
//!                          │    │
//!                          │    │
//!                    ┌─────▼────┴─────┐
//!     container host │ external proxy │
//!                    └─────┬────▲─────┘
//!                          │    │
//!                          │    │
//!                    ┌─────▼────┴─────┐◄──────┐
//!  sidecar container │ internal proxy │       │
//!                    └──┬─────────────┴──┐    │
//!         run container │ mirrord-layer  ├────┘
//!                       └────────────────┘
//! ```

#[cfg(not(target_os = "windows"))]
use std::os::unix::ffi::OsStrExt;
use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use futures::{SinkExt, StreamExt};
use mirrord_analytics::{
    AnalyticsReporter, CollectAnalytics, Reporter, read_correlation_id_from_env,
    read_kube_version_from_env,
};
use mirrord_config::{LayerConfig, external_proxy::MIRRORD_EXTPROXY_TLS_SETUP_PEM};
use mirrord_intproxy::{
    agent_conn::{AgentConnectInfo, AgentConnection},
    sidecar_protocol::{ExternalProxyCodec, SidecarMessage},
};
use mirrord_protocol::{ClientMessage, DaemonMessage, LogLevel, LogMessage};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::server::TlsStream;
use tokio_util::{either::Either, sync::CancellationToken};
use tracing::Level;

#[cfg(not(target_os = "windows"))]
use crate::util::detach_io;
use crate::{
    connection::AGENT_CONNECT_INFO_ENV_KEY,
    data::UserData,
    error::{CliResult, ExternalProxyError},
    execution::MIRRORD_EXECUTION_KIND_ENV,
    internal_proxy::connect_and_ping,
    serverless_split::HeldSplit,
    util::create_listen_socket,
};

/// Print the address for the caller (mirrord cli execution flow) so it can pass it
/// back to the layer instances via env var.
fn print_addr(listener: &TcpListener) -> io::Result<()> {
    let addr = listener.local_addr()?;
    println!("{addr}");
    Ok(())
}

/// The address this host sends from on its default route, which is the one a container is most
/// likely to reach it on.
///
/// Connecting a UDP socket sends nothing: it only makes the OS pick the route to the destination,
/// and with it the source address. `192.0.2.1` is in TEST-NET-1 (RFC 5737), which no network
/// routes, so the default route is the one picked. Without a default route, the connect fails.
fn default_route_ip() -> io::Result<IpAddr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9))?;
    Ok(socket.local_addr()?.ip())
}

#[mirrord_macros::boxed_future]
#[tracing::instrument(level = Level::INFO, skip_all, err)]
pub async fn proxy(
    config: LayerConfig,
    listen_port: u16,
    watch: drain::Watch,
    user_data: &UserData,
) -> CliResult<()> {
    tracing::info!(
        ?config,
        listen_port,
        version = env!("CARGO_PKG_VERSION"),
        "Starting mirrord-extproxy",
    );

    let agent_connect_info: AgentConnectInfo = std::env::var_os(AGENT_CONNECT_INFO_ENV_KEY)
        .ok_or(ExternalProxyError::MissingConnectInfo)
        .and_then(|var| {
            #[cfg(target_os = "windows")]
            let var = var.to_string_lossy();
            serde_json::from_slice(var.as_bytes()).map_err(|error| {
                let as_string = String::from_utf8_lossy(var.as_bytes()).into_owned();
                ExternalProxyError::DeseralizeConnectInfo(as_string, error)
            })
        })?;

    let execution_kind = std::env::var(MIRRORD_EXECUTION_KIND_ENV)
        .ok()
        .and_then(|execution_kind| execution_kind.parse().ok())
        .unwrap_or_default();

    let mut analytics = AnalyticsReporter::new(
        config.telemetry,
        execution_kind,
        watch,
        user_data.machine_id(),
        Some(config.key.as_str().to_owned()),
    );

    (&config).collect_analytics(analytics.get_mut());

    if let Some(correlation_id) = read_correlation_id_from_env() {
        analytics.get_mut().add("correlation_id", correlation_id);
    }
    if let Some((major, minor)) = read_kube_version_from_env() {
        analytics.get_mut().add("kube_version_major", major);
        analytics.get_mut().add("kube_version_minor", minor);
    }

    // This connection is just to keep the agent alive as long as the client side is running.
    let mut own_agent_conn =
        connect_and_ping(&config, agent_connect_info.clone(), &mut analytics).await?;

    let tls_acceptor = match std::env::var_os(MIRRORD_EXTPROXY_TLS_SETUP_PEM) {
        Some(path) => mirrord_tls_util::SecureChannelSetup::create_acceptor(Path::new(&path))
            .await
            .map_err(ExternalProxyError::Tls)?
            .into(),
        None => None,
    };

    let ip_addr = config
        .external_proxy
        .host_ip
        .or_else(|| default_route_ip().ok())
        .unwrap_or_else(|| Ipv4Addr::UNSPECIFIED.into());

    let listener = create_listen_socket(SocketAddr::new(ip_addr, listen_port))
        .map_err(ExternalProxyError::ListenerSetup)?;
    print_addr(&listener).map_err(ExternalProxyError::ListenerSetup)?;

    #[cfg(not(target_os = "windows"))]
    if let Err(error) = unsafe { detach_io() }.map_err(ExternalProxyError::SetSid) {
        tracing::warn!(%error, "unable to detach io");
    }

    let cancellation_token = CancellationToken::new();
    let held_split = HeldSplit::from_env(&config, cancellation_token.clone());
    let connections = Arc::new(AtomicUsize::new(0));
    let idle_timeout = config.external_proxy.idle_timeout;

    let mut initial_connection_timeout = Box::pin(tokio::time::sleep(Duration::from_secs(
        config.external_proxy.start_idle_timeout,
    )));

    let mut ping_pong_ticker = tokio::time::interval(Duration::from_secs(30));

    // Every way out of the loop is a `break`, so that the split is ended after it.
    let served: CliResult<()> = loop {
        tokio::select! {
            conn = listener.accept() => {
                match conn { Ok((stream, peer_addr)) => {
                    tracing::debug!(?peer_addr, "new connection");

                    // mirrord protocol messages are small and latency sensitive,
                    // buffering them with Nagle's algorithm only slows the session down.
                    if let Err(error) = stream.set_nodelay(true) {
                        tracing::warn!(%error, ?peer_addr, "failed to set TCP_NODELAY on an internal proxy connection");
                    }

                    let tls_acceptor = tls_acceptor.clone();
                    let connections = connections.clone();
                    let cancellation_token = cancellation_token.clone();
                    let connection_cancelation_token = cancellation_token.child_token();

                    let agent_conn = match connect_and_ping(&config, agent_connect_info.clone(), &mut analytics).await {
                        Ok(agent_conn) => agent_conn,
                        Err(error) => {
                            cancellation_token.cancel();
                            break Err(error.into());
                        }
                    };
                    connections.fetch_add(1, Ordering::Relaxed);

                    let fut = async move {
                        let stream = match tls_acceptor {
                            Some(tls_acceptor) => Either::Right(tls_acceptor.accept(stream).await?),
                            None => Either::Left(stream)
                        };

                        handle_connection(stream, peer_addr, agent_conn, connection_cancelation_token).await;

                        tracing::debug!(?peer_addr, "closed connection");

                        Ok::<(), std::io::Error>(())
                    };

                    tokio::spawn(async move {
                        if let Err(error) = fut.await {
                            tracing::error!(%error, "error handling proxy connection");
                        }

                        // Simple patch to allow idle_timeout by wating the timout period on each request before maybe calling the cancellation_token if no connections left
                        tokio::time::sleep(Duration::from_secs(idle_timeout)).await;

                        if connections.fetch_sub(1, Ordering::Relaxed) == 1 {
                            cancellation_token.cancel();

                            tracing::debug!(?peer_addr, "final connection, closing listener");
                        }
                    });
                } _ => {
                    break Ok(());
                }}
            }

            message = own_agent_conn.connection.recv() => {
                tracing::debug!(?message, "received message on own connection");

                match message {
                    Some(DaemonMessage::Pong) => continue,
                    Some(DaemonMessage::OperatorPing(id)) => {
                        own_agent_conn.connection.send(ClientMessage::OperatorPong(id)).await;
                    }
                    Some(DaemonMessage::LogMessage(LogMessage {
                        level: LogLevel::Error,
                        message,
                    })) => {
                        tracing::error!("agent log: {message}");
                    }
                    Some(DaemonMessage::LogMessage(LogMessage {
                        level: LogLevel::Warn,
                        message,
                    })) => {
                        tracing::warn!("agent log: {message}");
                    }
                    Some(DaemonMessage::Close(reason)) => {
                        break Err(
                            ExternalProxyError::PingPongFailed(format!(
                                "agent closed connection with message: {reason}"
                            )).into()
                        );
                    }
                    message @ Some(DaemonMessage::UdpOutgoing(_))
                    | message @ Some(DaemonMessage::Tcp(_))
                    | message @ Some(DaemonMessage::TcpSteal(_))
                    | message @ Some(DaemonMessage::TcpOutgoing(_))
                    | message @ Some(DaemonMessage::SeqpacketOutgoing(_))
                    | message @ Some(DaemonMessage::File(_))
                    | message @ Some(DaemonMessage::LogMessage(_))
                    | message @ Some(DaemonMessage::GetEnvVarsResponse(_))
                    | message @ Some(DaemonMessage::GetAddrInfoResponse(_))
                    | message @ Some(DaemonMessage::PauseTarget(_))
                    | message @ Some(DaemonMessage::SwitchProtocolVersionResponse(_))
                    | message @ Some(DaemonMessage::Vpn(_))
                    | message @ Some(DaemonMessage::ReverseDnsLookup(_)) => {
                        break Err(
                            ExternalProxyError::PingPongFailed(format!(
                                "agent sent an unexpected message: {message:?}"
                            )).into()
                        );
                    }
                    None => {
                        break Err(
                            ExternalProxyError::PingPongFailed(
                                "agent unexpectedly closed connection".to_owned(),
                            ).into()
                        );
                    }
                }
            }

            _ = ping_pong_ticker.tick() => {
                tracing::debug!("sending ping");

                own_agent_conn.connection.send(ClientMessage::Ping).await;
            }

            _ = initial_connection_timeout.as_mut(), if connections.load(Ordering::Relaxed) == 0 => {
                tracing::debug!("closing listener due to initial connection timeout");

                break Ok(());
            }

            _ = cancellation_token.cancelled() => {
                tracing::debug!("closing listener due to cancellation_token");

                break Ok(());
            }
        }
    };

    if let Some(held_split) = held_split {
        held_split.end().await;
    }

    served
}

#[tracing::instrument(level = Level::TRACE, skip(agent_conn))]
async fn handle_connection(
    stream: Either<TcpStream, TlsStream<TcpStream>>,
    peer_addr: SocketAddr,
    mut agent_conn: AgentConnection,
    cancellation_token: CancellationToken,
) {
    let mut stream = actix_codec::Framed::new(stream, ExternalProxyCodec::default());

    loop {
        tokio::select! {
            client_message = stream.next() => {
                match client_message {
                    Some(Ok(SidecarMessage::Agent(client_message))) => {
                        agent_conn.connection.send(client_message).await;
                    }
                    Some(Err(error)) => {
                        tracing::error!(?peer_addr, %error, "unable to recive message from intproxy");

                        break;
                    }
                    None => {
                        break;
                    }
                }
            }
            daemon_message = agent_conn.connection.recv() => {
                match daemon_message { Some(daemon_message) => {
                    if let Err(error) = stream.send(daemon_message).await {
                        tracing::error!(?peer_addr, %error, "unable to send message to intproxy");

                        break;
                    }
                } _ => {
                    break;
                }}
            }
            _ = cancellation_token.cancelled() => {
                tracing::debug!(?peer_addr, "closing connection due to cancellation_token");

                break;
            }
        }
    }
}
