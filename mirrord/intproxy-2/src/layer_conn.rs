use futures::TryStreamExt;
use mirrord_intproxy_protocol::{
    LayerToProxyMessage, LocalMessage, ProxyToLayerMessage, codec::CodecError,
};
use mirrord_protocol::{FileRequest, FileResponse};
use mirrord_protocol_api::client::{ClientError, MirrordClient};
use tracing::Level;

use crate::{api_ext::ClientResultExt, layer_init::LayerInfo};
use futures::SinkExt;

#[derive(Debug, thiserror::Error)]
pub enum LayerConnError {
    #[error(transparent)]
    Codec(#[from] CodecError),

    #[error(transparent)]
    Client(#[from] ClientError),

    #[error("received unexpected message from layer: {0:?}")]
    InvalidMessage(LayerToProxyMessage),
}

#[tracing::instrument(level = Level::TRACE)]
pub async fn new_layer_conn(layer: LayerInfo, client: MirrordClient) -> Result<(), LayerConnError> {
    let LayerInfo {
        stream,
        id: _,
        parent_id: _,
        process_info: _,
    } = layer;

    let (mut tx, mut rx) = mirrord_intproxy_protocol::codec::make_async_framed::<
        LocalMessage<ProxyToLayerMessage>,
        LocalMessage<LayerToProxyMessage>,
    >(stream);

    loop {
        match rx.try_next().await {
            Ok(Some(LocalMessage { message_id, inner })) => tx
                .send(LocalMessage {
                    message_id,
                    inner: handle_request(inner, &client).await?,
                })
                .await
                .expect("TODO(intproxy2)"),
            Ok(None) => break Ok(()),
            Err(err) => return Err(err.into()),
        }
    }
}

#[tracing::instrument(level = Level::TRACE)]
async fn handle_request(
    msg: LayerToProxyMessage,
    client: &MirrordClient,
) -> Result<ProxyToLayerMessage, LayerConnError> {
    match msg {
        LayerToProxyMessage::NewSession(..) => {
            return Err(LayerConnError::InvalidMessage(msg));
        }

        LayerToProxyMessage::File(file_request) => handle_file_request(file_request, client)
            .await
            .map(ProxyToLayerMessage::File),

        LayerToProxyMessage::GetAddrInfo(..)
        | LayerToProxyMessage::Outgoing(..)
        | LayerToProxyMessage::Incoming(..)
        | LayerToProxyMessage::GetEnv(..) => {
            todo!("this type is not handled yet");
        }
    }
}

#[tracing::instrument(level = Level::TRACE)]
pub async fn handle_file_request(
    req: FileRequest,
    client: &MirrordClient,
) -> Result<FileResponse, LayerConnError> {
    macro_rules! handle_message {
        (
            $message:ident,
            with_response { $($req:ident => $resp:ident,)* }
        ) => {
            match req {
                $(FileRequest::$req(request) => {
                    let resp = client.make_request(request).await.extract_response_err()?;
                    Ok(FileResponse::$resp(resp))
                },)*
            }
        }
    }

    handle_message!(req,
        with_response {
            Open => Open,
            OpenRelative => Open,
            Read => Read,
            ReadLimited => ReadLimited,
            Seek => Seek,
            Write => Write,
            WriteLimited => WriteLimited,
            Access => Access,
            Xstat => Xstat,
            XstatFs => XstatFs,
            FdOpenDir => OpenDir,
            ReadDir => ReadDir,
            GetDEnts64 => GetDEnts64,
            ReadLink => ReadLink,
            ReadDirBatch => ReadDirBatch,
            StatFs => XstatFs,
            XstatFsV2 => XstatFsV2,
            StatFsV2 => XstatFsV2,
            MakeDir => MakeDir,
            MakeDirAt => MakeDir,
            RemoveDir => RemoveDir,
            Unlink => Unlink,
            UnlinkAt => Unlink,
            Rename => Rename,
            Ftruncate => Ftruncate,
            Futimens => Futimens,
            Fchown => Fchown,
            Fchmod => Fchmod,
            CloseDir => Close,
            Close => Close,
        }
    )
}
