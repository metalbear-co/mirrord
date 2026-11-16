use futures::TryStreamExt;
use mirrord_intproxy_protocol::{LayerToProxyMessage, ProxyToLayerMessage, codec::CodecError};
use tokio_util::sync::CancellationToken;
use tracing::Level;

use crate::layer_init::LayerInfo;



#[tracing::instrument(level = Level::TRACE, skip(cancel))]
pub async fn new_layer_conn(layer: LayerInfo, cancel: CancellationToken) -> Result<(), CodecError> {
    let LayerInfo {
        stream,
        id: _,
        parent_id: _,
        process_info: _,
    } = layer;

    let (tx, mut rx) = mirrord_intproxy_protocol::codec::make_async_framed::<
        ProxyToLayerMessage,
        LayerToProxyMessage,
    >(stream);

    loop {
        tokio::select! {
            () = cancel.cancelled() => {
                break Ok(());
            }

            msg = rx.try_next() => {
                match msg {
                    Ok(Some(msg)) => {
                        tracing::info!(?msg, "message received lfgo");
                    },
                    Ok(None) => {
                        break Ok(());
                    }
                    Err(err) => {
                        return Err(err);
                    },
                }
            }
        }
    }
}
