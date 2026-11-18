//! The internal proxy that sits between the layers of the user's processes and the agent, built on
//! `mirrord-protocol-api`. Being written to replace `mirrord-intproxy`.

#![warn(clippy::indexing_slicing)]

use std::fmt::Debug;

use layer_init::{LayerInitError, LayerInitializer};
use mirrord_protocol_api::client::MirrordClient;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

mod layer_conn;
mod layer_init;
mod process_termination;

mod api_ext;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    LayerInit(#[from] LayerInitError),
}

type Result<T> = ::core::result::Result<T, Error>;

pub struct Intproxy {
    client: MirrordClient,
    layer_handler: LayerInitializer,
}

impl Intproxy {
    pub async fn new(client: MirrordClient, listener: TcpListener) -> Result<Self> {
        Ok(Self {
            client,
            layer_handler: LayerInitializer::new(listener),
        })
    }

    pub async fn run(self, cancel: CancellationToken) -> Result<()> {
        let Self {
            client,
            mut layer_handler,
        } = self;

        Ok(layer_handler.run(cancel.child_token(), &client).await?)
    }
}
