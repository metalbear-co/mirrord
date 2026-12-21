use std::path::Path;

use bincode::BorrowDecode;
use futures::{SinkExt, TryStreamExt};
use mirrord_console::protocol::{
    CONTEXT_OFFER_TARGET, CONTEXT_VERSION, ContextAccepted, ContextRecord, Hello,
};
use mirrord_intproxy_protocol::codec::{AsyncDecoder, AsyncEncoder};
use mirrord_protocol::DecodeCtx;
use tokio::{
    io::BufReader,
    net::{TcpListener, TcpStream},
};
use tracing::metadata::LevelFilter;
use tracing_subscriber::{fmt::format::FmtSpan, prelude::*};

struct ConnectionWrapper {
    conn: BufReader<TcpStream>,
}

impl ConnectionWrapper {
    fn new(conn: TcpStream) -> Self {
        Self {
            conn: BufReader::new(conn),
        }
    }

    /// The next message, or `None` once the client is gone or sent something unreadable.
    async fn next_message<T>(&mut self) -> Option<T>
    where
        T: for<'de> BorrowDecode<'de, DecodeCtx>,
    {
        let mut decoder: AsyncDecoder<T, _> = AsyncDecoder::new(&mut self.conn);
        decoder
            .try_next()
            .await
            .inspect_err(|error| tracing::error!(%error, "failed to receive message from client"))
            .ok()
            .flatten()
    }

    /// Answers the client's context offer, so it sends each record's
    /// [`RecordContext`](mirrord_console::protocol::RecordContext).
    async fn accept_context(&mut self) {
        let mut encoder: AsyncEncoder<ContextAccepted, _> = AsyncEncoder::new(self.conn.get_mut());
        let accepted = ContextAccepted {
            version: CONTEXT_VERSION,
        };
        if let Err(error) = encoder.send(accepted).await {
            tracing::warn!(%error, "failed to accept the client's record context");
        }
    }
}

async fn serve_connection(conn: TcpStream) {
    let mut wrapper = ConnectionWrapper::new(conn);

    let client_info = match wrapper.next_message::<Hello>().await {
        Some(hello) => {
            tracing::info!("Client connected - process info {hello:?}");
            hello
        }
        None => {
            tracing::error!("Client disconnected without sending the `Hello` message");
            return;
        }
    };

    let process_name = client_info
        .process_info
        .args
        .first()
        .and_then(|program| Path::new(program).file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();

    while let Some(ContextRecord { record, context }) = wrapper.next_message().await {
        if record.metadata.target == CONTEXT_OFFER_TARGET {
            wrapper.accept_context().await;
            continue;
        }

        // A record sent late, because it was logged before the console was reachable, shows
        // when it was logged.
        let origin = match context {
            Some(context) => format!(
                "{process_name} pid {} at {}",
                context.pid,
                humantime::format_rfc3339_micros(context.time)
            ),
            None => format!("{process_name} pid {}", client_info.process_info.id),
        };

        let logger = log::logger();

        logger.log(
            &log::Record::builder()
                .args(format_args!("{origin}: {:?}", record.message))
                .file(record.file.as_deref())
                .level(record.metadata.level.into())
                .module_path(record.module_path.as_deref())
                .target(&record.metadata.target)
                .line(record.line)
                .build(),
        );
    }

    tracing::info!("Client disconnected pid: {:?}", client_info.process_info.id);
}

#[tokio::main]
async fn main() {
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_thread_ids(true)
                .with_span_events(FmtSpan::NEW | FmtSpan::CLOSE)
                .compact(),
        )
        .with(
            tracing_subscriber::EnvFilter::builder()
                .with_env_var("MIRRORD_LOG")
                .with_default_directive(LevelFilter::TRACE.into())
                .from_env_lossy(),
        )
        .init();

    let listener = TcpListener::bind("0.0.0.0:11233")
        .await
        .expect("failed to setup TCP listener");

    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                tracing::info!("accepted connection from {peer}");
                tokio::spawn(serve_connection(stream));
            }
            Err(e) => {
                tracing::error!("failed to accept connection: {e:?}");
            }
        }
    }
}
