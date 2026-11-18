use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use std::{net::SocketAddr, time::Duration};

use futures::SinkExt;
use futures::TryStreamExt;
use mirrord_intproxy_protocol::{
    LayerId, LayerToProxyMessage, LocalMessage, NewSessionRequest, ProcessInfo,
    ProxyToLayerMessage,
    codec::{AsyncDecoder, AsyncEncoder, CodecError},
};
use mirrord_protocol_api::client::MirrordClient;
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;
use tracing::Level;

use std::io;

use crate::layer_conn::new_layer_conn;
use crate::process_termination::terminate_processes;

pub struct LayerInitializer {
    listener: TcpListener,
    next_layer_id: LayerId,
    connected_layer_pids: Arc<Mutex<HashMap<LayerId, i32>>>,
}

const DESCRIPTOR_EXHAUSTION_BACKOFF: Duration = Duration::from_millis(100);

#[derive(Debug, PartialEq, Eq)]
enum AcceptFailure {
    /// A single pending connection failed, for example because the layer's process exited while
    /// its connection sat in the backlog. The listener is fine, so the loop moves on.
    Connection,
    /// The process or system is out of descriptors. The pending connection stays in the backlog
    /// and `accept` would fail again immediately, so the loop waits before retrying.
    DescriptorExhaustion,
    /// Anything else means the listener itself can no longer be relied on.
    Fatal,
}

impl AcceptFailure {
    fn classify(error: &io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::Interrupted => Self::Connection,
            _ if is_descriptor_exhaustion(error) => Self::DescriptorExhaustion,
            _ => Self::Fatal,
        }
    }
}

#[derive(Debug)]
pub struct LayerInfo {
    pub stream: TcpStream,
    pub id: LayerId,
    /// [`LayerId`] of the fork parent.
    pub parent_id: Option<LayerId>,
    /// Process information for the connecting layer.
    pub process_info: ProcessInfo,
}

#[derive(thiserror::Error, Debug)]
pub enum LayerInitError {
    #[error("failed to accept a layer connection: {0}")]
    Accept(io::Error),
    #[error(transparent)]
    Codec(#[from] CodecError),
    #[error("layer did not send any message")]
    NoMessage,
    #[error("layer registered an invalid process ID: {0}")]
    InvalidProcessId(i32),
    #[error("layer sent unexpected message: {0:?}")]
    UnexpectedMessage(LayerToProxyMessage),
}

impl LayerInitializer {
    pub fn new(listener: TcpListener) -> Self {
        Self {
            listener,
            next_layer_id: LayerId(0),
            connected_layer_pids: Default::default(),
        }
    }

    /// Does the initial round-trip handshake with the layer.
    #[tracing::instrument(level = Level::INFO, skip(stream, cancel), ret)]
    async fn initialize_layer(
        stream: TcpStream,
        layer_address: SocketAddr,
        id: LayerId,
        cancel: &CancellationToken,
        connected_layers: &Mutex<HashMap<LayerId, i32>>,
    ) -> Result<Option<LayerInfo>, LayerInitError> {
        let mut decoder: AsyncDecoder<LocalMessage<LayerToProxyMessage>, _> =
            AsyncDecoder::new(stream);

        let msg = tokio::select! {
            biased;
            msg = decoder.try_next() => msg?.ok_or(LayerInitError::NoMessage)?,
            _ = cancel.cancelled() => return Ok(None),
        };

        let NewSessionRequest {
            parent_layer,
            process_info,
        } = match msg.inner {
            LayerToProxyMessage::NewSession(request) => request,
            other => return Err(LayerInitError::UnexpectedMessage(other)),
        };
        if process_info.pid <= 0 {
            return Err(LayerInitError::InvalidProcessId(process_info.pid));
        }

        let layerid_reuse = connected_layers
            .lock()
            .unwrap()
            .insert(id, process_info.pid);

        if let Some(old_pid) = layerid_reuse {
            panic!(
                "LayerId reuse detected: old pid={old_pid}, new pid={}",
                process_info.pid
            )
        }

        let mut encoder: AsyncEncoder<LocalMessage<ProxyToLayerMessage>, _> =
            AsyncEncoder::new(decoder.into_inner());

        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(None),
            result = encoder.send(LocalMessage {
                message_id: msg.message_id,
                inner: ProxyToLayerMessage::NewSession(id),
            }) => result?,
        };

        Ok(Some(LayerInfo {
            stream: encoder.into_inner(),
            id,
            parent_id: parent_layer,
            process_info,
        }))
    }

    #[tracing::instrument(level = Level::TRACE, skip(self), ret, err)]
    pub async fn run(
        &mut self,
        cancel: CancellationToken,
        client: &MirrordClient,
    ) -> Result<(), LayerInitError> {
        let mut out_of_descriptors = false;

        loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    tracing::debug!("token cancelled, exiting");
                    break Ok(());
                },
                result = self.listener.accept() => {
                    let (stream, layer_address) = match result {
                        Ok(accepted) => {
                            if std::mem::take(&mut out_of_descriptors) {
                                tracing::info!("Descriptors are available again, accepting layer connections");
                            }
                            accepted
                        }
                        Err(error) => match AcceptFailure::classify(&error) {
                            AcceptFailure::Connection => {
                                tracing::warn!(%error, "Failed to accept a layer connection, skipping it");
                                continue;
                            }
                            AcceptFailure::DescriptorExhaustion => {
                                if !std::mem::replace(&mut out_of_descriptors, true) {
                                    tracing::warn!(
                                        %error,
                                        backoff = ?DESCRIPTOR_EXHAUSTION_BACKOFF,
                                        "Out of descriptors while accepting a layer connection, backing off until one is free",
                                    );
                                }
                                tokio::select! {
                                    _ = cancel.cancelled() => break Ok(()),
                                    _ = tokio::time::sleep(DESCRIPTOR_EXHAUSTION_BACKOFF) => continue,
                                }
                            }
                            AcceptFailure::Fatal => {
                                break Err(LayerInitError::Accept(error));
                            }
                        },
                    };
                    // Layer requests are small and strictly request-response, so Nagle's
                    // algorithm only adds latency to every hooked libc call.
                    if let Err(error) = stream.set_nodelay(true) {
                        tracing::warn!(%error, %layer_address, "Failed to set TCP_NODELAY on a layer connection");
                    }

                    let id = self.next_layer_id;
                    self.next_layer_id.0 += 1;
                    let connected_layer_pids = self.connected_layer_pids.clone();
                    let cancel_child = cancel.child_token();
                    let client = client.clone_with_new_queue(NonZeroUsize::new(16).unwrap()).await;

                    tokio::spawn(async move {
                        let layer = Self::initialize_layer(
                            stream,
                            layer_address,
                            id,
                            &cancel_child,
                            &connected_layer_pids,
                        ).await;

                        match layer {
                            Ok(Some(new_layer)) => {
                                tracing::info!(?new_layer, "new layer connected");
                                tokio::spawn(async move {
                                    match new_layer_conn(new_layer, client, cancel_child).await {
                                        Ok(()) => {
                                            tracing::info!(?id, ?layer_address, "layer exited");
                                            connected_layer_pids.lock().unwrap().remove(&id).expect("did not have entry for connected layer");
                                        },
                                        Err(err) => {
                                            tracing::error!(?err, "error while reading from layer");
                                            // TODO(intproxy2) check the type of error and if it implies
                                            // the process is dead, remove pid from list.
                                        },
                                    }
                                });
                            },
                            Ok(None) => {}
                            Err(err) => {
                                tracing::error!(?err, "failed to setup connection with layer");
                            },
                        }
                    });
                }
            }
        }
    }
}

impl Drop for LayerInitializer {
    fn drop(&mut self) {
        let processes = self.connected_layer_pids.lock().unwrap();
        if let Err(err) = terminate_processes(processes.values().cloned()) {
            tracing::error!(?err, "failed to terminate layer processes");
        };
    }
}

#[cfg(unix)]
fn is_descriptor_exhaustion(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(nix::libc::EMFILE | nix::libc::ENFILE)
    )
}

#[cfg(windows)]
fn is_descriptor_exhaustion(error: &io::Error) -> bool {
    error.raw_os_error() == Some(winapi::um::winsock2::WSAEMFILE)
}
