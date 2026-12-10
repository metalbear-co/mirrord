//! Producer mode: a long-running service that writes the messages it is handed to Kafka.
//!
//! The operator's Kafka e2e tests run outside the cluster, where the brokers' in-cluster
//! addresses don't resolve. On a cluster shared by many runs (staging), a test opens a
//! port-forward to one deployment of this mode and hands it the messages. Elsewhere (kind, local
//! clusters), and on staging whenever this service declines a request, the test falls back to a
//! Job whose pod runs a one-shot producer.
//!
//! Protocol, one exchange per TCP connection:
//!
//! 1. The client writes one [`Request`] as a JSON line.
//! 2. The service answers one [`Reply`] as a JSON line and closes the connection.
//!
//! A deployed producer answers clients built for older or newer producer code, which fall back to
//! their Job only when they can read the answer as [`Reply::OtherSource`]. So what a client of
//! any version gets before its source hash matches stays the same from one version to the next:
//! the [`MAX_REQUEST_BYTES`] cap and [`REQUEST_READ_TIMEOUT`] on reading the line, the newline
//! check in [`parse`], the [`Envelope`] it decodes, the `result` tag and the `other_source` reply
//! with its `source_hash` field.
//!
//! The messages take the shape of the one-shot producer's `OUTPUT_TOPIC_<name>` env vars, and the
//! records come out as that producer (the Java client) writes them: the same partition for the
//! same key, records up to 10 MiB, and a topic that does not exist yet is created with one
//! partition.
//!
//! Nothing here checks who the caller is or which brokers it names: the service writes to, and
//! creates topics on, any bootstrap address its pod can reach. It is meant to listen on loopback
//! and be reached over a port-forward, which takes the right to port-forward to its pod. On staging the tests name only
//! the plain listener of the test Kafka cluster, which accepts unauthenticated writes and topic
//! creation from any pod in the cluster, so for those brokers it gives a caller nothing an
//! in-cluster pod doesn't already have. The limits below keep one bad request or stalled client
//! from taking the service down for every other run.

use std::{
    collections::{BTreeMap, HashMap},
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, anyhow, bail};
use rdkafka::{
    ClientConfig,
    admin::{AdminClient, AdminOptions, NewTopic, TopicReplication},
    client::DefaultClientContext,
    error::RDKafkaErrorCode,
    message::{Header, OwnedHeaders},
    producer::{FutureProducer, FutureRecord, Producer},
};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::Semaphore,
    task::JoinSet,
    time::{sleep, timeout},
};

/// Env var that switches the app into producer mode, holding the address to listen on
/// (`127.0.0.1:9000`; a port-forward reaches loopback inside the pod).
pub const LISTEN_VAR: &str = "KAFKA_PRODUCER_LISTEN";

/// Largest request line accepted. A test sends at most a few dozen short messages per call; the
/// one-shot producer of the Job fallback takes each topic's messages in one env var, capped at
/// 128 KiB.
const MAX_REQUEST_BYTES: u64 = 4 * 1024 * 1024;

/// Largest record the producer sends, the Java client's `max.request.size` the tests set for the
/// oversized-message test. The broker side of that limit is the topic's own config.
const MAX_MESSAGE_BYTES: usize = 10 * 1024 * 1024;

/// Largest sum of padded values in one request. The biggest test payload is 2 MiB; this leaves
/// room for a few of them while keeping one request's memory bounded.
const MAX_REQUEST_PAYLOAD_BYTES: usize = 32 * 1024 * 1024;

/// How long a client may take to send its request line. A test writes it right after the
/// port-forward opens, so a client still silent after this is stuck or gone.
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Connections served at once. Further ones wait in the kernel's listen backlog (128, tokio's
/// default) and past that in TCP's connect retries, rather than being refused. Staging CI runs a
/// job's Kafka tests at most 8 at a time (the `staging-kafka` test group) and each connection
/// lasts one send, so this is room for 8 such jobs sending at the same moment.
const MAX_CONNECTIONS: usize = 64;

/// Distinct bootstrap addresses whose clients are kept. Staging tests use one cluster; past
/// this the cache is emptied, and requests in flight keep the clients they hold.
const MAX_CACHED_CLUSTERS: usize = 8;

/// Pause after a failed `accept`, so a failure that repeats (no file descriptors free) doesn't spin.
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(100);

/// How long a record may wait for delivery, the Java client's default `delivery.timeout.ms`.
const DELIVERY_TIMEOUT_MS: &str = "120000";

/// How long a send waits for room in the local queue before it fails.
const QUEUE_TIMEOUT: Duration = Duration::from_secs(30);

/// Hash of this file, which the client compares with the hash of the producer source it expects.
/// A client built for different producer code then sends its messages through its Job fallback
/// rather than through a service that may handle them differently.
const SOURCE_HASH: u64 = fnv1a(include_str!("producer.rs").as_bytes());

/// 64-bit FNV-1a. Clients compute the same hash over the same file, so this stays the plain
/// published algorithm.
const fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut rest = bytes;
    // A slice pattern rather than an iterator, which a const fn can't use.
    while let [byte, tail @ ..] = rest {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
        rest = tail;
    }
    hash
}

fn source_hash() -> String {
    format!("{SOURCE_HASH:016x}")
}

/// The part of a request every producer version reads the same way, checked before the rest so
/// a client written for other producer code gets [`Reply::OtherSource`] even when the rest of
/// its request has another shape.
#[derive(Deserialize)]
struct Envelope {
    /// [`SOURCE_HASH`] of the producer source the client expects, as 16 hex digits.
    source_hash: String,
}

#[derive(Deserialize)]
struct Request {
    /// Bootstrap servers of the cluster to write to.
    bootstrap_servers: String,
    topics: Vec<OutputTopic>,
}

#[derive(Deserialize)]
struct OutputTopic {
    name: String,
    messages: Vec<OutputMessage>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OutputMessage {
    key: String,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    value: String,
    /// Size in bytes to pad the value to with `a`, for payloads too large to send literally.
    #[serde(default)]
    value_size: Option<usize>,
}

#[derive(Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
enum Reply {
    /// Every message was written and acknowledged by the broker.
    Sent,
    /// Nothing was written: this service runs other producer code than the client expects.
    OtherSource { source_hash: String },
    /// The request was refused or a write failed; messages before the failure may be written.
    Error { error: String },
}

/// The Kafka clients of one cluster, created on its first request and kept for the next.
struct Clients {
    producer: FutureProducer,
    admin: AdminClient<DefaultClientContext>,
}

impl Clients {
    fn new(bootstrap_servers: &str) -> anyhow::Result<Self> {
        let mut config = ClientConfig::new();
        config
            .set("bootstrap.servers", bootstrap_servers)
            // librdkafka's Java-compatible hash: a key lands on the partition the Java client
            // picks, the empty key the tests send included, so ordering matches the one-shot
            // producer's.
            .set("partitioner", "murmur2")
            // The default of the Java client the one-shot producer uses (3.9): no duplicates or
            // reordering on retry.
            .set("enable.idempotence", "true")
            .set("message.max.bytes", MAX_MESSAGE_BYTES.to_string())
            .set("message.timeout.ms", DELIVERY_TIMEOUT_MS);

        Ok(Self {
            producer: config
                .create()
                .with_context(|| anyhow!("failed to create a producer for {bootstrap_servers}"))?,
            admin: config.create().with_context(|| {
                anyhow!("failed to create an admin client for {bootstrap_servers}")
            })?,
        })
    }

    /// Creates the topics that don't exist yet, with one partition, as the one-shot producer does.
    async fn create_missing_topics(&self, names: &[&str]) -> anyhow::Result<()> {
        let topics = names
            .iter()
            .map(|name| NewTopic::new(name, 1, TopicReplication::Fixed(1)))
            .collect::<Vec<_>>();

        for result in self
            .admin
            .create_topics(&topics, &AdminOptions::new())
            .await
            .context("failed to create topics")?
        {
            match result {
                Ok(_) | Err((_, RDKafkaErrorCode::TopicAlreadyExists)) => {}
                Err((name, code)) => bail!("failed to create topic {name}: {code}"),
            }
        }

        Ok(())
    }

    /// Writes one topic's messages in order, each acknowledged before the next is sent, and logs
    /// where each one landed, as the one-shot producer does.
    async fn send(&self, peer: SocketAddr, topic: OutputTopic) -> anyhow::Result<()> {
        for message in topic.messages {
            let headers =
                message
                    .headers
                    .iter()
                    .fold(OwnedHeaders::new(), |headers, (key, value)| {
                        headers.insert(Header {
                            key,
                            value: Some(value),
                        })
                    });
            let value = inflate(message.value, message.value_size);

            let delivery = self
                .producer
                .send(
                    FutureRecord::to(&topic.name)
                        .key(&message.key)
                        .payload(&value)
                        .headers(headers),
                    QUEUE_TIMEOUT,
                )
                .await
                .map_err(|(error, _)| error)
                .with_context(|| anyhow!("failed to write a message to {}", topic.name))?;
            println!(
                "{peer}: wrote to {} partition {} offset {}",
                topic.name, delivery.partition, delivery.offset
            );
        }

        Ok(())
    }
}

/// Refuses the request when a message's value, once padded, exceeds [`MAX_MESSAGE_BYTES`], or
/// when the request's padded values together exceed [`MAX_REQUEST_PAYLOAD_BYTES`]. Checked before
/// any value is padded, any client created or any topic created.
fn check_payload(topics: &[OutputTopic]) -> anyhow::Result<()> {
    let mut total: usize = 0;
    for topic in topics {
        for message in &topic.messages {
            let size = message.value_size.unwrap_or(0).max(message.value.len());
            if size > MAX_MESSAGE_BYTES {
                bail!(
                    "a message to {} is {size} bytes, over the {MAX_MESSAGE_BYTES}-byte record limit",
                    topic.name
                );
            }
            total = total.saturating_add(size);
        }
    }
    if total > MAX_REQUEST_PAYLOAD_BYTES {
        bail!(
            "the request's values add up to {total} bytes, over the {MAX_REQUEST_PAYLOAD_BYTES}-byte \
             limit per request; split it into several sends"
        );
    }
    Ok(())
}

/// Pads `value` with `a` up to `size` bytes, keeping it as the prefix so a test can rebuild the
/// expected payload. The fill is ASCII, so the byte count is the character count.
fn inflate(mut value: String, size: Option<usize>) -> String {
    if let Some(size) = size
        && size > value.len()
    {
        value.extend(std::iter::repeat_n('a', size - value.len()));
    }
    value
}

/// Clients per bootstrap address, shared by every connection, at most [`MAX_CACHED_CLUSTERS`]. A
/// producer that hit a fatal error (an idempotence error after a broker lost records it had
/// acknowledged) fails every later write, so its entry is replaced on the next request.
#[derive(Default, Clone)]
struct Registry(Arc<Mutex<HashMap<String, Arc<Clients>>>>);

impl Registry {
    fn clients(&self, bootstrap_servers: &str) -> anyhow::Result<Arc<Clients>> {
        let mut clients = self
            .0
            .lock()
            .map_err(|_| anyhow!("a request panicked while holding the client registry"))?;
        if let Some(existing) = clients.get(bootstrap_servers) {
            let Some((code, reason)) = existing.producer.client().fatal_error() else {
                return Ok(existing.clone());
            };
            eprintln!(
                "the producer for {bootstrap_servers} hit a fatal error ({code}: {reason}), \
                 creating a new one"
            );
            clients.remove(bootstrap_servers);
        }
        let created = Arc::new(Clients::new(bootstrap_servers)?);
        if clients.len() >= MAX_CACHED_CLUSTERS {
            clients.clear();
        }
        clients.insert(bootstrap_servers.to_owned(), created.clone());
        Ok(created)
    }
}

async fn handle(peer: SocketAddr, request: Request, registry: &Registry) -> anyhow::Result<Reply> {
    check_payload(&request.topics)?;

    let clients = registry.clients(&request.bootstrap_servers)?;
    let names = request
        .topics
        .iter()
        .map(|topic| topic.name.as_str())
        .collect::<Vec<_>>();
    clients.create_missing_topics(&names).await?;

    // Topics go out side by side and each topic's messages in order, as in the one-shot producer.
    let mut sends = JoinSet::new();
    for topic in request.topics {
        let clients = clients.clone();
        sends.spawn(async move { clients.send(peer, topic).await });
    }
    while let Some(sent) = sends.join_next().await {
        sent.context("a send task panicked")??;
    }

    Ok(Reply::Sent)
}

/// Reads the request out of one line, or the reply that refuses it.
fn parse(line: &str) -> Result<Request, Reply> {
    if !line.ends_with('\n') {
        return Err(Reply::Error {
            error: format!(
                "the request must be one line ending in a newline and at most \
                 {MAX_REQUEST_BYTES} bytes"
            ),
        });
    }
    let envelope: Envelope = serde_json::from_str(line).map_err(|error| Reply::Error {
        error: format!("the request is not JSON with a source_hash: {error}"),
    })?;
    if envelope.source_hash != source_hash() {
        return Err(Reply::OtherSource {
            source_hash: source_hash(),
        });
    }
    serde_json::from_str(line).map_err(|error| Reply::Error {
        error: format!("the request is not JSON of the expected shape: {error}"),
    })
}

async fn serve_connection(stream: TcpStream, registry: Registry) -> anyhow::Result<()> {
    let peer = stream
        .peer_addr()
        .context("failed to read the client's address")?;
    let (read, mut write) = stream.into_split();

    let mut line = String::new();
    timeout(
        REQUEST_READ_TIMEOUT,
        BufReader::new(read.take(MAX_REQUEST_BYTES)).read_line(&mut line),
    )
    .await
    .with_context(|| {
        anyhow!("{peer} sent no complete request line within {REQUEST_READ_TIMEOUT:?}, closing")
    })?
    .context("failed to read the request")?;

    let reply = match parse(&line) {
        Ok(request) => handle(peer, request, &registry)
            .await
            .unwrap_or_else(|error| Reply::Error {
                error: format!("{error:#}"),
            }),
        Err(reply) => reply,
    };
    // Stdout for answers, stderr only for failures: on staging stderr is logged at ERROR, which
    // the error-log alert counts.
    match &reply {
        Reply::Sent => println!("{peer}: sent"),
        Reply::OtherSource { .. } => {
            println!("{peer}: refused, the client expects other producer code");
        }
        Reply::Error { error } => eprintln!("{peer}: failed: {error}"),
    }

    let mut reply = serde_json::to_vec(&reply).context("failed to serialize the reply")?;
    reply.push(b'\n');
    write
        .write_all(&reply)
        .await
        .context("failed to write the reply")?;
    write
        .shutdown()
        .await
        .context("failed to close the connection")
}

/// Serves producer requests on `listen` until the process is stopped.
pub async fn serve(listen: &str) -> anyhow::Result<()> {
    let listener = TcpListener::bind(listen)
        .await
        .with_context(|| anyhow!("failed to listen on {listen}"))?;
    println!(
        "producer listening on {listen}, source hash {}",
        source_hash()
    );

    let registry = Registry::default();
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let slot = slots
            .clone()
            .acquire_owned()
            .await
            .context("the connection limit was closed")?;
        // A failed accept is either about one connection (a client that went away before it was
        // accepted) or passing (no file descriptor free until a connection closes), so the loop
        // logs it, waits and accepts again rather than ending the service.
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(error) => {
                eprintln!("failed to accept a connection: {error}");
                sleep(ACCEPT_RETRY_DELAY).await;
                continue;
            }
        };
        let registry = registry.clone();
        tokio::spawn(async move {
            if let Err(error) = serve_connection(stream, registry).await {
                eprintln!("connection failed: {error:#}");
            }
            drop(slot);
        });
    }
}
