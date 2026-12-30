use std::ops::Not;

use futures::TryStreamExt;
use mirrord_intproxy_protocol::{
    LayerToProxyMessage, LocalMessage, ProxyToLayerMessage, codec::CodecError,
};
use mirrord_protocol::{
    DnsLookupError, FileRequest, FileResponse, ResolveErrorKindInternal, ResponseError,
    dns::{ADDRINFO_V2_VERSION, AddressFamily, GetAddrInfoRequestV2, GetAddrInfoResponse},
};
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

        LayerToProxyMessage::GetAddrInfo(request) => handle_dns_request(request, client).await,

        LayerToProxyMessage::GetEnv(request) => Ok(ProxyToLayerMessage::GetEnv(
            client.make_request(request).await.extract_response_err()?,
        )),

        LayerToProxyMessage::Outgoing(..) | LayerToProxyMessage::Incoming(..) => {
            todo!("this type is not handled yet");
        }
    }
}

#[tracing::instrument(level = Level::TRACE, ret)]
async fn handle_dns_request(
    request: GetAddrInfoRequestV2,
    client: &MirrordClient,
) -> Result<ProxyToLayerMessage, LayerConnError> {
    if matches!(request.family, AddressFamily::Ipv6Only)
        && ADDRINFO_V2_VERSION.matches(client.protocol_version()).not()
    {
        tracing::warn!(
            "The agent version you're using does not support DNS queries for IPv6 addresses. \
            This version will only fetch IPv4 address. \
            Please update to a newer agent image for better IPv6 support."
        );
    }

    let response = client.make_request(request).await.extract_response_err()?;

    // The agent can't resolve anything in this state, and the application would only see a generic
    // lookup failure. Failing the layer shows the user how to fix it.
    // FIXME(intproxy2) this should fail the whole session, not only the layer that made the lookup.
    if let Err(ResponseError::DnsLookup(DnsLookupError {
        kind: ResolveErrorKindInternal::PermissionDenied,
    })) = &response
    {
        return Ok(ProxyToLayerMessage::ProxyFailed {
            agent_reported: false,
            message: "mirrord-agent failed to perform DNS lookup, permission denied. \
                This indicates that your Kubernetes cluster is hardened, \
                and the agent might not be fully functional. \
                You might need to enable the `agent.privileged` configuration option"
                .to_owned(),
        });
    }

    Ok(ProxyToLayerMessage::GetAddrInfo(GetAddrInfoResponse(
        response,
    )))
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
