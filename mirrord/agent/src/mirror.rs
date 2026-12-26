use std::{
    collections::{HashMap, VecDeque},
    ops::RangeInclusive,
};

use futures::StreamExt;
use mirrord_nightly_polyfill::error::Report;
use mirrord_protocol::{
    ConnectionId, DaemonMessage, LogMessage, Port, RequestId,
    tcp::{
        ChunkedRequest, ChunkedRequestBodyV1, ChunkedRequestStartV2, DaemonTcp,
        HttpRequestMetadata, IncomingTrafficTransportType, InternalHttpBodyNew,
        InternalHttpRequest, LayerTcp, MODE_AGNOSTIC_HTTP_REQUESTS, NewTcpConnectionV1,
        NewTcpConnectionV2, TcpClose, TcpData,
    },
};
use tokio::task::JoinSet;
use tokio_stream::StreamMap;
use tracing::{Level, instrument};

use crate::{
    AgentError,
    error::AgentResult,
    http::{
        filter::{HttpFilter, add_invocation_headers},
        restate,
    },
    incoming::{
        BufferBodyError, IncomingStream, IncomingStreamItem, MirrorHandle, MirroredHttp,
        MirroredTraffic, RedirectorTaskError,
    },
    util::protocol_version::ClientProtocolVersion,
};

/// How many mirrored HTTP requests [`TcpMirrorApi`] filters at once, off the client's loop.
///
/// While this many are being filtered, [`TcpMirrorApi`] stops taking new traffic from the
/// [`MirrorHandle`]. Its channels then fill up and drop the excess at the source, instead of
/// the requests piling up in the agent's memory.
const MAX_ONGOING_REQUESTS: usize = 32;

/// Agent client's API for using the TCP mirror feature.
///
/// Wrapper over a [`MirrorHandle`].
pub struct TcpMirrorApi {
    mirror_handle: MirrorHandle,
    incoming_streams: StreamMap<ConnectionId, IncomingStream>,
    protocol_version: ClientProtocolVersion,
    connection_ids_iter: RangeInclusive<ConnectionId>,
    queued_messages: VecDeque<DaemonTcp>,
    port_filters: HashMap<Port, HttpFilter>,
    ongoing_requests: JoinSet<Option<MirroredHttp>>,
}

impl TcpMirrorApi {
    /// Constant [`RequestId`] for mirrored HTTP requests returned from this struct.
    ///
    /// Each mirrored HTTP request is sent to the client with a distinct [`ConnectionId`]
    /// and [`RequestId`] 0. This makes the code simpler.
    ///
    /// Since `mirrord-intproxy` processes requests independently, this is fine.
    const REQUEST_ID: RequestId = 0;

    pub fn new(mirror_handle: MirrorHandle, protocol_version: ClientProtocolVersion) -> Self {
        Self {
            mirror_handle,
            incoming_streams: Default::default(),
            protocol_version,
            connection_ids_iter: 0..=ConnectionId::MAX,
            queued_messages: Default::default(),
            port_filters: Default::default(),
            ongoing_requests: Default::default(),
        }
    }

    pub async fn handle_client_message(&mut self, message: LayerTcp) -> AgentResult<()> {
        match message {
            LayerTcp::ConnectionUnsubscribe(id) => {
                self.incoming_streams.remove(&id);
            }
            LayerTcp::PortSubscribe(port) => {
                self.mirror_handle.mirror(port).await?;
                self.queued_messages
                    .push_back(DaemonTcp::SubscribeResult(Ok(port)));
            }
            LayerTcp::PortSubscribeFilteredHttp(port, filter) => {
                // Convert from protocol HttpFilter to agent HttpFilter
                let agent_filter = HttpFilter::new(&filter)
                    .await
                    .map_err(Box::new)
                    .map_err(AgentError::InvalidHttpFilter)?;

                self.mirror_handle.mirror(port).await?;
                self.port_filters.insert(port, agent_filter);
                self.queued_messages
                    .push_back(DaemonTcp::SubscribeResult(Ok(port)));
            }
            LayerTcp::PortUnsubscribe(port) => {
                self.port_filters.remove(&port);
                self.mirror_handle.stop_mirror(port);
            }
        }

        Ok(())
    }

    #[instrument(level = Level::TRACE, ret)]
    async fn next(
        handle: &mut MirrorHandle,
        ongoing: &mut JoinSet<Option<MirroredHttp>>,
        version: &ClientProtocolVersion,
        filters: &HashMap<Port, HttpFilter>,
    ) -> Result<MirroredTraffic, RedirectorTaskError> {
        use MirroredTraffic as M;
        loop {
            return tokio::select! {
                Some(finished) = ongoing.join_next() => {
                    match finished {
                        Ok(Some(http)) => {
                            Ok(M::Http(http))
                        },
                        Ok(None) => continue,
                        Err(error) => {
                            tracing::error!(
                                ?error,
                                "HTTP mirror body buffer/filter task panicked. This is a bug in the agent, please report it"
                            );
                            continue
                        }
                    }
                }
                Some(next) = handle.next(), if ongoing.len() < MAX_ONGOING_REQUESTS => {
                    match next? {
                        M::Tcp(tcp) => {
                            if filters.contains_key(&tcp.info.original_destination.port()) {
                                continue
                            } else {
                                Ok(M::Tcp(tcp))
                            }
                        }

                        M::Http(mut http) if version.matches(&MODE_AGNOSTIC_HTTP_REQUESTS) => {
                            let port = http.info.original_destination.port();
                            let Some(filter) = filters.get(&port) else {
                                return Ok(M::Http(http));
                            };

                            // We allow filters to block the task they're running on
                            // if they need to do more work, so we want to run them
                            // on `ongoing` to not lose work when another branch
                            // wins the select!. In the case of jq filters this would
                            // be extra bad because it would cause jq worker process
                            // churn when this branch's future is dropped, which happens
                            // all the time.

                            if filter.is_async() {
                                let filter = filter.clone();
                                ongoing.spawn(async move {
                                    // A Restate invocation is matched once, with the client
                                    // headers from its body.
                                    if !reads_invocation_headers(&filter, &http) {
                                        let (parts, body) = http.parts_and_body();
                                        if filter.matches(parts, body).await {
                                            return Some(http);
                                        }
                                    }

                                    if needs_more_than_head(&filter, &http) {
                                        match_with_body(filter, http).await
                                    } else {
                                        None
                                    }
                                });
                                continue;
                            }

                            // A Restate invocation is matched once, with the client headers
                            // from its body.
                            if reads_invocation_headers(filter, &http) {
                                ongoing.spawn(match_with_body(filter.clone(), http));
                                continue;
                            }

                            let (parts, body) = http.parts_and_body();
                            if filter.matches(parts, body).await {
                                return Ok(M::Http(http));
                            }

                            if needs_more_than_head(filter, &http) {
                                let filter = filter.clone();
                                ongoing.spawn(match_with_body(filter, http));
                            }
                            continue
                        }

                        M::Http(http) => {
                            Ok(M::Http(http))
                        }
                    }
                }
                else => std::future::pending().await,
            };
        }
    }

    pub async fn recv(&mut self) -> AgentResult<DaemonMessage> {
        if let Some(message) = self.queued_messages.pop_front() {
            return Ok(DaemonMessage::Tcp(message));
        }

        let message = tokio::select! {
            Some((id, item)) = self.incoming_streams.next() => match item {
                IncomingStreamItem::Data(data) => DaemonTcp::Data(TcpData {
                    connection_id: id,
                    bytes: data.into(),
                }),
                IncomingStreamItem::NoMoreData => DaemonTcp::Data(TcpData {
                    connection_id: id,
                    bytes: Default::default(),
                }),
                IncomingStreamItem::Frame(frame) => {
                    DaemonTcp::HttpRequestChunked(ChunkedRequest::Body(ChunkedRequestBodyV1 {
                        frames: vec![frame],
                        is_last: false,
                        connection_id: id,
                        request_id: Self::REQUEST_ID,
                    }))
                }
                IncomingStreamItem::NoMoreFrames => {
                    DaemonTcp::HttpRequestChunked(ChunkedRequest::Body(ChunkedRequestBodyV1 {
                        frames: Default::default(),
                        is_last: true,
                        connection_id: id,
                        request_id: Self::REQUEST_ID,
                    }))
                }
                IncomingStreamItem::Finished(Ok(())) => {
                    DaemonTcp::Close(TcpClose { connection_id: id })
                }
                IncomingStreamItem::Finished(Err(error)) => {
                    self.queued_messages.push_back(DaemonTcp::Close(TcpClose { connection_id: id }));
                    return Ok(DaemonMessage::LogMessage(LogMessage::warn(format!(
                        "Mirrored connection {id} failed: {}",
                        Report::new(error)
                    ))));
                }
            },

            traffic = Self::next(&mut self.mirror_handle, &mut self.ongoing_requests, &self.protocol_version, &self.port_filters) => match traffic? {
                MirroredTraffic::Tcp(tcp) if self.protocol_version.matches(&MODE_AGNOSTIC_HTTP_REQUESTS) => {
                    let id = self.connection_ids_iter.next().ok_or(AgentError::ExhaustedConnectionId)?;
                    let connection = NewTcpConnectionV1 {
                        connection_id: id,
                        remote_address: tcp.info.peer_addr.ip(),
                        destination_port: tcp.info.original_destination.port(),
                        source_port: tcp.info.peer_addr.port(),
                        local_address: tcp.info.local_addr.ip(),
                    };
                    let message = NewTcpConnectionV2 {
                        connection,
                        transport: tcp
                            .info
                            .tls_connector
                            .map(|tls| tls.transport_type(&self.protocol_version))
                            .unwrap_or(IncomingTrafficTransportType::Tcp),
                    };
                    self.incoming_streams.insert(id, tcp.stream);
                    DaemonTcp::NewConnectionV2(message)
                }

                MirroredTraffic::Tcp(tcp) => {
                    if tcp.info.tls_connector.is_some() {
                        return Ok(DaemonMessage::LogMessage(LogMessage::error(format!(
                            "A TLS connection was not mirrored due to mirrord-protocol version requirement: {}",
                            *MODE_AGNOSTIC_HTTP_REQUESTS,
                        ))));
                    }

                    if self.port_filters.contains_key(&tcp.info.original_destination.port()) {
                        return Ok(DaemonMessage::LogMessage(LogMessage::warn(
                            "TCP traffic skipped due to HTTP filter on this port".to_owned()
                        )));
                    }

                    let id = self.connection_ids_iter.next().ok_or(AgentError::ExhaustedConnectionId)?;
                    self.incoming_streams.insert(id, tcp.stream);

                    let message = NewTcpConnectionV1 {
                        connection_id: id,
                        remote_address: tcp.info.peer_addr.ip(),
                        destination_port: tcp.info.original_destination.port(),
                        source_port: tcp.info.peer_addr.port(),
                        local_address: tcp.info.local_addr.ip(),
                    };
                    DaemonTcp::NewConnectionV1(message)
                }

                MirroredTraffic::Http(http) if self.protocol_version.matches(&MODE_AGNOSTIC_HTTP_REQUESTS) => {
                    let id = self.connection_ids_iter.next().ok_or(AgentError::ExhaustedConnectionId)?;

                    self.incoming_streams.insert(id, http.stream);

                    let message = ChunkedRequestStartV2 {
                        connection_id: id,
                        request_id: Self::REQUEST_ID,
                        metadata: HttpRequestMetadata::V1 {
                            source: http.info.peer_addr,
                            destination: http.info.original_destination,
                        },
                        transport: http
                            .info
                            .tls_connector
                            .as_ref()
                            .map(|tls| tls.transport_type(&self.protocol_version))
                            .unwrap_or(IncomingTrafficTransportType::Tcp),
                        request: InternalHttpRequest {
                            method: http.request_head.parts.method,
                            uri: http.request_head.parts.uri,
                            headers: http.request_head.parts.headers,
                            version: http.request_head.parts.version,
                            body: InternalHttpBodyNew {
                                frames: http.request_head.body_head,
                                is_last: http.request_head.body_finished,
                            },
                        },
                    };
                    DaemonTcp::HttpRequestChunked(ChunkedRequest::StartV2(message))
                }

                MirroredTraffic::Http(..) => {
                    return Ok(DaemonMessage::LogMessage(LogMessage::error(format!(
                        "An HTTP request was not mirrored due to mirrord-protocol version requirement: {}",
                        *MODE_AGNOSTIC_HTTP_REQUESTS,
                    ))));
                }
            },

            else => std::future::pending().await,
        };

        Ok(DaemonMessage::Tcp(message))
    }
}

/// Whether `filter` may match `http` on more than its head: a body filter on its body, a header
/// filter on the client headers in the start of a Restate invocation's body.
fn needs_more_than_head(filter: &HttpFilter, http: &MirroredHttp) -> bool {
    filter.needs_body() || reads_invocation_headers(filter, http)
}

/// Whether `filter` matches on headers and `http` is a Restate invocation, so the filter needs the
/// client headers from the start of its body.
fn reads_invocation_headers(filter: &HttpFilter, http: &MirroredHttp) -> bool {
    filter.reads_headers() && restate::is_invocation(&http.request_head.parts)
}

/// Buffers the body of a request that `filter` can't decide on its head alone, and matches it:
/// the start of a Restate invocation's body for the client headers in it, and the whole body for
/// a body filter. A request whose body fails to buffer is matched on what was read: its headers,
/// with the client headers of an invocation when they were read, and no body.
async fn match_with_body(filter: HttpFilter, mut http: MirroredHttp) -> Option<MirroredHttp> {
    let invocation = reads_invocation_headers(&filter, &http);
    if invocation && let Err(error) = http.buffer_invocation_prefix().await {
        // The copy of the request broke (the request failed, or the copy fell behind and lost
        // frames), so there is nothing whole to mirror.
        if matches!(error, BufferBodyError::Conn(_)) {
            tracing::debug!(
                error = %Report::new(&error),
                "the copy of a Restate invocation broke before its client headers"
            );
            return None;
        }
        restate::warn_client_headers_unread(&error);
    }
    if filter.needs_body()
        && let Err(error) = http.buffer_body().await
    {
        tracing::debug!(?error, "failed to buffer request body");
        // Without a body, only the headers can match, and those of any other request already
        // failed to match on its head. A broken copy has nothing whole left to mirror.
        if !invocation || matches!(error, BufferBodyError::Conn(_)) {
            return None;
        }
    }
    if invocation && let Some(headers) = http.invocation_headers() {
        add_invocation_headers(&mut http.request_head.parts, headers);
    }
    let (parts, body) = http.parts_and_body();
    filter.matches(parts, body).await.then_some(http)
}
