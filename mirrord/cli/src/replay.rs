//! Handler for the `mirrord replay` command.
//!
//! A local session keeps the HTTP requests it received for the local application. This command
//! lists them and sends them to the application again, through the HTTP API of the session.
//!
//! The operator can also keep the split-queue messages that it routed to a session. The
//! `messages` and `send-message` subcommands list those and publish one to the session's output
//! queue again, through the operator's `queuereplays` resource.

use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex, MutexGuard},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use http::{Request, StatusCode};
use kube::{Api, Client};
use mirrord_config::{
    LayerFileConfig,
    config::{ConfigContext, MirrordConfig},
};
use mirrord_operator::{
    client::{NoClientCert, OperatorApi, session_login},
    crd::{MirrordOperatorCrd, NewOperatorFeature, OPERATOR_STATUS_NAME},
};
use mirrord_session_monitor_client::{
    SessionClient, SessionConnection, SessionError, connect_to_session, find_session_endpoint,
    sessions_dir,
};
use mirrord_session_monitor_protocol::{
    CapturedBody, CapturedRequest, CapturedRequestSummary, OperatorRoute, REPLAY_REQUESTS_ROUTE,
    ReplayOptions, ReplayRun, SessionInfo, SessionOperatorAccess,
};
use prettytable::{Table, format, row};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    CliResult,
    config::{ReplayArgs, ReplayFormat, ReplaySubcommand},
    error::CliError,
    session::load_sessions,
    ui::server::login_client_key,
};

/// The entrypoint for the `replay` command.
#[mirrord_macros::boxed_future]
pub(crate) async fn replay_command(args: ReplayArgs) -> CliResult<()> {
    let session = local_session(args.session_id.as_deref()).await?;
    let client = &session.client;

    match args.command {
        ReplaySubcommand::List => {
            let requests: Vec<CapturedRequestSummary> = get(client, REPLAY_REQUESTS_ROUTE).await?;

            match args.format {
                ReplayFormat::Json => print_json(&requests)?,
                ReplayFormat::Pretty => print_list(&requests),
            }
        }

        ReplaySubcommand::Show { id } => {
            let request: CapturedRequest =
                get(client, format!("{REPLAY_REQUESTS_ROUTE}/{id}")).await?;

            match args.format {
                ReplayFormat::Json => print_json(&request)?,
                ReplayFormat::Pretty => print_request(&request),
            }
        }

        ReplaySubcommand::Send {
            id,
            headers,
            remove_headers,
        } => {
            let options = replay_options(&headers, &remove_headers)?;

            let response = client
                .post(format!("{REPLAY_REQUESTS_ROUTE}/{id}/replay"))
                .json(&options)
                .send()
                .await
                .map_err(replay_error)?;
            let run: ReplayRun = response.json().await.map_err(replay_error)?;

            match args.format {
                ReplayFormat::Json => print_json(&run)?,
                ReplayFormat::Pretty => {
                    // The session can drop the request while the replay runs, to make room for
                    // newer ones. The response of the replay is still worth printing.
                    let original =
                        get::<Vec<CapturedRequestSummary>>(client, REPLAY_REQUESTS_ROUTE)
                            .await
                            .ok()
                            .and_then(|requests| {
                                requests.into_iter().find(|request| request.id == id)
                            })
                            .map(|request| request.status.zip(request.duration_ms));

                    print_run(id, original, &run);
                }
            }
        }

        ReplaySubcommand::Messages => {
            let messages = list_queue_messages(&session.info).await?;

            match args.format {
                ReplayFormat::Json => print_json(&messages)?,
                ReplayFormat::Pretty => print_messages(&messages),
            }
        }

        ReplaySubcommand::SendMessage { id } => {
            let replayed = replay_queue_message(&session.info, id).await?;

            match args.format {
                ReplayFormat::Json => print_json(&replayed)?,
                ReplayFormat::Pretty => println!(
                    "Published message {id} to the session's queue again{} (replay {}).",
                    replayed
                        .message_id
                        .map(|message_id| format!(" as {message_id}"))
                        .unwrap_or_default(),
                    replayed.replay_count,
                ),
            }
        }
    }

    Ok(())
}

/// Returns the local session `session_id`, or the only running local session when `session_id`
/// is `None`.
async fn local_session(session_id: Option<&str>) -> CliResult<SessionConnection> {
    if let Some(session_id) = session_id {
        let sessions_dir = sessions_dir()
            .ok_or_else(|| CliError::Replay("could not determine home directory".to_owned()))?;

        let endpoint = find_session_endpoint(&sessions_dir, session_id)
            .ok_or_else(|| CliError::Replay(format!("no local session has id `{session_id}`")))?;

        return connect_to_session(&endpoint.sentinel_path)
            .await
            .map_err(replay_error);
    }

    let mut sessions = load_sessions().await?;
    match sessions.len() {
        0 => Err(CliError::Replay(
            "no local mirrord session is running".to_owned(),
        )),
        1 => Ok(sessions.swap_remove(0)),
        _ => {
            let ids = sessions
                .iter()
                .map(|session| session.info.session_id.as_str())
                .collect::<Vec<_>>()
                .join(", ");

            Err(CliError::Replay(format!(
                "several local sessions are running, pass `--session-id` with one of: {ids}"
            )))
        }
    }
}

/// Returns the options that set the `headers`, each in `NAME: VALUE` format, and remove the
/// headers named in `remove_headers`.
///
/// The options hold one value for each header, so a header named twice is an error, whether in
/// another case or once in each list.
fn replay_options(headers: &[String], remove_headers: &[String]) -> CliResult<ReplayOptions> {
    let set = headers.iter().map(|header| {
        let (name, value) = header.split_once(':').ok_or_else(|| {
            CliError::Replay(format!("header `{header}` is not in `NAME: VALUE` format"))
        })?;

        Ok::<_, CliError>((name, Some(value.trim().to_owned())))
    });
    let removed = remove_headers.iter().map(|name| Ok((name.as_str(), None)));

    let mut options = ReplayOptions::default();
    for change in set.chain(removed) {
        let (name, value) = change?;
        // Header names are not case-sensitive.
        let key = name.trim().to_ascii_lowercase();
        if options.headers.insert(key, value).is_some() {
            return Err(CliError::Replay(format!(
                "header `{}` is given more than once, and a replay can only set it to one value \
                or remove it",
                name.trim()
            )));
        }
    }

    Ok(options)
}

/// Path of the operator's `queuereplays` resource.
const QUEUE_REPLAYS_PATH: &str = "/apis/operator.metalbear.co/v1/queuereplays";

/// A queue message that the operator kept for a session, as the operator serves it.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct KeptMessage {
    id: u64,
    captured_at: String,
    event: serde_json::Value,
    body_size: usize,
    body_preview: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    not_replayable: Option<String>,
    replay_count: u32,
}

/// The operator's answer to publishing a kept queue message again.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ReplayedMessage {
    id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    message_id: Option<String>,
    replay_count: u32,
}

/// Lists the queue messages that the operator kept for the session `info`.
pub(crate) async fn list_queue_messages(info: &SessionInfo) -> CliResult<Vec<KeptMessage>> {
    let path = format!(
        "{QUEUE_REPLAYS_PATH}?session_key={}",
        url_encoded(session_key(info)?)
    );

    let request = Request::get(path)
        .body(Vec::new())
        .map_err(|error| CliError::Replay(error.to_string()))?;

    operator_request(info, request, READ_TIMEOUT, || {
        CliError::Replay(format!(
            "the operator didn't list the queue messages within {} seconds",
            READ_TIMEOUT.as_secs()
        ))
    })
    .await
}

/// Publishes the queue message `id` that the operator kept for the session `info` to the
/// session's output queue again.
pub(crate) async fn replay_queue_message(
    info: &SessionInfo,
    id: u64,
) -> CliResult<ReplayedMessage> {
    let body = serde_json::to_vec(&serde_json::json!({
        "session_key": session_key(info)?,
        "id": id,
    }))?;
    let request = Request::post(QUEUE_REPLAYS_PATH)
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(body)
        .map_err(|error| CliError::Replay(error.to_string()))?;

    operator_request(info, request, PUBLISH_TIMEOUT, || {
        CliError::Replay(format!(
            "the operator didn't answer within {} seconds, so it's unknown whether it published \
             message {id} again; list the messages to see its replay count",
            PUBLISH_TIMEOUT.as_secs()
        ))
    })
    .await
}

/// The operator session key of the session `info`. Only sessions through the operator have one.
fn session_key(info: &SessionInfo) -> CliResult<&str> {
    info.key
        .as_deref()
        .filter(|_| info.is_operator)
        .ok_or_else(|| {
            CliError::Replay(
                "this session doesn't run through the operator, and only the operator keeps \
                 queue messages"
                    .to_owned(),
            )
        })
}

fn url_encoded(text: &str) -> String {
    url::form_urlencoded::byte_serialize(text.as_bytes()).collect()
}

/// How long building a kube client may take. Bounds an auth-exec plugin that blocks on an expired
/// credential.
const CLIENT_BUILD_TIMEOUT: Duration = Duration::from_secs(15);

/// How long the operator may take to answer a read, such as the list of kept messages. kube sets
/// no read timeout, so an API server that accepts the connection and never answers would hang the
/// call.
const READ_TIMEOUT: Duration = Duration::from_secs(15);

/// How long the operator may take to publish a message again. The operator itself waits up to
/// about 35 seconds for a Kafka broker to take the message.
const PUBLISH_TIMEOUT: Duration = Duration::from_secs(45);

/// Everything that [`build_client`] reads from a session, so that sessions share a cached client
/// only when they would build the same one.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ClientKey {
    access: SessionOperatorAccess,
    context: Option<String>,
}

impl ClientKey {
    /// Fails for a session that doesn't say how it reaches the operator, rather than reaching
    /// the operator of this process's kubeconfig, which can be another cluster.
    fn new(info: &SessionInfo) -> CliResult<Self> {
        let access = match &info.operator_access {
            Some(SessionOperatorAccess {
                route: OperatorRoute::Unknown,
                ..
            }) => {
                return Err(CliError::Replay(
                    "the session reaches the operator in a way that this mirrord version \
                     doesn't know, use the mirrord version that started the session"
                        .to_owned(),
                ));
            }
            Some(SessionOperatorAccess {
                route: OperatorRoute::Kubeconfig { files: None },
                ..
            }) => {
                return Err(CliError::Replay(
                    "the session reads no kubeconfig file, as in a pod with an in-cluster \
                     configuration, so there is no way to tell which operator it reaches"
                        .to_owned(),
                ));
            }
            Some(access) => access.clone(),
            None => {
                return Err(CliError::Replay(format!(
                    "the session doesn't record how it reaches the operator: a mirrord version \
                     older than {version} started it, or the path of its kubeconfig could not \
                     be recorded. Restart it with mirrord {version} to replay its queue messages",
                    version = env!("CARGO_PKG_VERSION")
                )));
            }
        };

        Ok(Self {
            access,
            context: info.context.clone(),
        })
    }
}

/// A [`ClientKey`] with the fingerprint of the login token that the client carries, for a session
/// that reaches the operator through a login, so that a `mirrord login` again or a
/// `mirrord logout` doesn't leave a client with the old token in the cache.
type CacheKey = (ClientKey, Option<String>);

type OperatorClients = HashMap<CacheKey, Client>;

/// Kube clients for the operators that serve `queuereplays`, so that the Replay tab of
/// `mirrord ui` doesn't run the auth plugin of the kubeconfig on every poll.
static OPERATOR_CLIENTS: LazyLock<Mutex<OperatorClients>> = LazyLock::new(Default::default);

/// Sends `request` to the operator of the session `info`, through the kubeconfig or login,
/// context and baggage that the session uses, and returns the JSON response.
///
/// Returns `timed_out()` when the answer doesn't arrive whole within `timeout`.
async fn operator_request<T: DeserializeOwned>(
    info: &SessionInfo,
    request: Request<Vec<u8>>,
    timeout: Duration,
    timed_out: impl FnOnce() -> CliError,
) -> CliResult<T> {
    let key = cache_key(ClientKey::new(info)?).await?;
    let client = operator_client(key.clone()).await?;
    let Ok(answer) = tokio::time::timeout(timeout, client.request_text(request)).await else {
        lock_clients().remove(&key);
        return Err(timed_out());
    };
    let text = answer.map_err(|error| {
        // A stale CA, server address or credential fails every later request too, so the next
        // call builds the client again. Only an answer of the operator itself, which a 401 is
        // not, keeps the client.
        let operator_answered =
            matches!(&error, kube::Error::Api(response) if response.code != 401);
        if !operator_answered {
            lock_clients().remove(&key);
        }

        match error {
            // The operator says why it refused, for example that queue replay is off.
            kube::Error::Api(response) => CliError::Replay(response.message),
            error => CliError::Replay(error.to_string()),
        }
    })?;

    serde_json::from_str(&text).map_err(|error| CliError::Replay(error.to_string()))
}

/// `key` with the fingerprint of the login that a client for it would carry now.
async fn cache_key(key: ClientKey) -> CliResult<CacheKey> {
    let login = match &key.access.route {
        OperatorRoute::Login { url } => Some(login_client_key(
            &session_login(url)
                .await
                .map_err(|error| CliError::Replay(error.to_string()))?,
        )),
        _ => None,
    };

    Ok((key, login))
}

/// A client built for `key`, once its operator says that it serves `queuereplays`.
async fn operator_client(key: CacheKey) -> CliResult<Client> {
    if let Some(client) = lock_clients().get(&key).cloned() {
        return Ok(client);
    }

    let client = tokio::time::timeout(CLIENT_BUILD_TIMEOUT, build_client(&key.0))
        .await
        .map_err(|_| {
            CliError::Replay(format!(
                "connecting to the cluster took longer than {} seconds",
                CLIENT_BUILD_TIMEOUT.as_secs()
            ))
        })??;

    let operator = tokio::time::timeout(
        READ_TIMEOUT,
        Api::<MirrordOperatorCrd>::all(client.clone()).get(OPERATOR_STATUS_NAME),
    )
    .await
    .map_err(|_| {
        CliError::Replay(format!(
            "the operator didn't answer within {} seconds",
            READ_TIMEOUT.as_secs()
        ))
    })?
    .map_err(|error| CliError::Replay(format!("couldn't read the operator: {error}")))?;
    operator
        .spec
        .require_feature(NewOperatorFeature::QueueReplay)?;

    lock_clients().insert(key, client.clone());
    Ok(client)
}

async fn build_client(key: &ClientKey) -> CliResult<Client> {
    let error = |error: &dyn std::fmt::Display| CliError::Replay(error.to_string());

    // The operator client of a run reads only these settings of its config.
    let mut layer_config = LayerFileConfig::default()
        .generate_config(&mut ConfigContext::default().strict_env(true))
        .map_err(|e| error(&e))?;
    layer_config.kube_context = key.context.clone();
    layer_config.accept_invalid_certificates = key.access.accept_invalid_certificates;
    layer_config.baggage = key.access.baggage.clone();
    let login_url = match &key.access.route {
        OperatorRoute::Kubeconfig { files } => {
            // The recorded paths are already expanded, and the loader expands `kubeconfig` again.
            layer_config.kubeconfig = files.as_ref().map(|files| files.replace('$', "$$"));
            None
        }
        OperatorRoute::Login { url } => Some(url.as_str()),
        OperatorRoute::Unknown => {
            return Err(CliError::Replay(
                "the session reaches the operator in an unknown way".to_owned(),
            ));
        }
    };

    let mut config = OperatorApi::<NoClientCert>::session_client_config(&layer_config, login_url)
        .await
        .map_err(|e| error(&e))?;
    // kube retries every method on 429, 503 and 504, and a retried publish would send the
    // message again.
    config.default_retry = false;

    // Building the client runs the context's auth-exec plugin synchronously, which must not hold
    // the runtime thread, or `CLIENT_BUILD_TIMEOUT` couldn't fire.
    tokio::task::spawn_blocking(move || Client::try_from(config))
        .await
        .map_err(|e| error(&e))?
        .map_err(|e| error(&e))
}

fn lock_clients() -> MutexGuard<'static, OperatorClients> {
    OPERATOR_CLIENTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn print_messages(messages: &[KeptMessage]) {
    if messages.is_empty() {
        println!(
            "The operator keeps no queue messages for this session yet. It keeps the SQS and \
            Kafka messages that it routes to the session, for an hour."
        );
        return;
    }

    let mut table = Table::new();
    table.set_format(*format::consts::FORMAT_CLEAN);
    table.add_row(row!["ID", "QUEUE", "MESSAGE", "SIZE", "BODY", "REPLAYS"]);
    for message in messages {
        let field = |kind: &str, name: &str| message.event.get(kind)?.get(name).cloned();
        let queue = field("queue_message", "queue_name")
            .or_else(|| field("kafka_message", "topic"))
            .and_then(|name| name.as_str().map(str::to_owned));
        let queue = queue.as_deref().unwrap_or("-");
        let message_id = field("queue_message", "message_id")
            .and_then(|id| id.as_str().map(str::to_owned))
            .or_else(|| {
                let partition = field("kafka_message", "partition")?.as_i64()?;
                let offset = field("kafka_message", "offset")?.as_i64()?;
                Some(format!("{partition}@{offset}"))
            })
            .unwrap_or_else(|| "-".to_owned());
        let preview: String = message.body_preview.chars().take(40).collect();
        let replays = match &message.not_replayable {
            Some(reason) => format!("can't be replayed: {reason}"),
            None => message.replay_count.to_string(),
        };

        table.add_row(row![
            message.id,
            printable(queue),
            printable(&message_id),
            format!("{} B", message.body_size),
            printable(&preview.replace('\n', " ")),
            replays
        ]);
    }

    table.printstd();
}

async fn get<T: DeserializeOwned>(client: &SessionClient, path: impl Into<String>) -> CliResult<T> {
    let response = client.get(path).send().await.map_err(replay_error)?;

    response.json().await.map_err(replay_error)
}

fn replay_error(error: SessionError) -> CliError {
    match error {
        // The session API of a mirrord version without replay answers the replay routes with an
        // empty 404.
        SessionError::Upstream { status, body }
            if status == StatusCode::NOT_FOUND && body.is_empty() =>
        {
            CliError::Replay(
                "the session was started by a mirrord version that doesn't keep requests"
                    .to_owned(),
            )
        }

        // The session says why it refused, for example that the request can't be replayed.
        SessionError::Upstream { body, .. } if !body.is_empty() => CliError::Replay(body),

        error => CliError::Replay(error.to_string()),
    }
}

fn print_json<T: Serialize>(value: &T) -> CliResult<()> {
    println!("{}", escaped_json(&serde_json::to_string(value)?));
    Ok(())
}

/// Returns `json` with every control character and every character that changes the direction of
/// text written as a `\u` escape, which JSON reads as the same character.
///
/// serde_json only escapes the control characters up to U+001F, so DEL, the C1 controls and the
/// direction changes would reach the terminal.
fn escaped_json(json: &str) -> String {
    let mut escaped = String::with_capacity(json.len());
    for c in json.chars() {
        if c.is_control() || is_direction_change(c) {
            escaped.push_str(&format!("\\u{:04x}", u32::from(c)));
        } else {
            escaped.push(c);
        }
    }

    escaped
}

/// Returns whether `c` is one of the marks, embeddings, overrides and isolates of the Unicode
/// bidirectional algorithm.
fn is_direction_change(c: char) -> bool {
    matches!(
        c,
        '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

fn print_list(requests: &[CapturedRequestSummary]) {
    if requests.is_empty() {
        println!(
            "The session has no requests yet. It keeps the HTTP requests that it steals or \
            mirrors, except health probes."
        );
        return;
    }

    let mut table = Table::new();
    table.set_format(*format::consts::FORMAT_CLEAN);
    table.add_row(row![
        "ID", "METHOD", "PATH", "STATUS", "TOOK", "AGE", "REPLAYS"
    ]);
    for request in requests {
        let replays = match &request.not_replayable {
            Some(reason) => format!("can't be replayed: {reason}"),
            None => request.replay_count.to_string(),
        };
        table.add_row(row![
            request.id,
            printable(&request.method),
            printable(&request.path),
            request
                .status
                .map_or_else(|| "-".to_owned(), |status| status.to_string()),
            request
                .duration_ms
                .map_or_else(|| "-".to_owned(), |millis| format!("{millis} ms")),
            age(request.captured_at_ms),
            replays
        ]);
    }

    table.printstd();
}

fn print_request(request: &CapturedRequest) {
    let summary = &request.summary;
    println!(
        "{} {} {}   (request {}, {} on port {}, {} ago)",
        printable(&summary.method),
        printable(&summary.path),
        request.version,
        summary.id,
        summary.mode,
        summary.port,
        age(summary.captured_at_ms),
    );
    print_headers_and_body(&request.headers, &request.body);

    match &request.response {
        Some(response) => println!(
            "\nResponse: {}",
            status_and_duration(response.status, response.duration_ms)
        ),
        None => println!("\nResponse: none, the application hasn't answered"),
    }

    for run in &request.replays {
        println!(
            "Replay {}: {}",
            run.number,
            status_and_duration(run.response.status, run.response.duration_ms)
        );
    }

    if let Some(reason) = &summary.not_replayable {
        println!("Can't be replayed: {reason}");
    }
}

/// Prints the response to the replay `run` of request `id`, next to the status and duration in
/// milliseconds of the response to the `original` request.
///
/// `original` is [`None`] when the session no longer lists the request or the lookup failed, and
/// holds [`None`] when the local application never answered it.
fn print_run(id: u64, original: Option<Option<(u16, u64)>>, run: &ReplayRun) {
    let original = match original {
        Some(Some((status, duration_ms))) => status_and_duration(status, duration_ms),
        Some(None) => "no response".to_owned(),
        None => "unknown".to_owned(),
    };

    println!(
        "Replay {} of request {id}: {}   (original: {original})",
        run.number,
        status_and_duration(run.response.status, run.response.duration_ms),
    );
    print_headers_and_body(&run.response.headers, &run.body);
}

fn print_headers_and_body(headers: &[(String, String)], body: &CapturedBody) {
    for (name, value) in headers {
        println!("{}: {}", printable(name), printable(value));
    }

    let text = printable(&body.text);
    match (body.size, body.truncated) {
        (0, false) => {}
        (0, true) => println!("\n(no body arrived in time)"),
        (_, false) => println!("\n{text}"),
        (_, true) => println!("\n{text}\n(only the start of the body is shown)"),
    }
}

/// Returns `text` with its control characters escaped, except tabs and line breaks, and with the
/// characters that change the direction of text escaped.
///
/// The text comes from HTTP traffic, which anyone who can reach the target can send. A terminal
/// would run the escape sequences in it, and would show the text after a change of direction in
/// another order than it has.
fn printable(text: &str) -> String {
    let mut printable = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let keep = match c {
            '\n' | '\t' => true,
            // On its own, a carriage return moves the cursor back over what is already printed.
            '\r' => chars.peek() == Some(&'\n'),
            c => !c.is_control() && !is_direction_change(c),
        };

        if keep {
            printable.push(c);
        } else {
            printable.extend(c.escape_default());
        }
    }

    printable
}

fn status_and_duration(status: u16, duration_ms: u64) -> String {
    format!("{status} in {duration_ms} ms")
}

/// How long ago `unix_millis` was, rounded down to whole seconds.
fn age(unix_millis: u64) -> String {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH + Duration::from_millis(unix_millis))
        .unwrap_or_default();

    humantime::format_duration(Duration::from_secs(elapsed.as_secs())).to_string()
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::escape_sequence("a\u{1b}[31mb", "a\\u{1b}[31mb")]
    #[case::bell("a\u{7}b", "a\\u{7}b")]
    #[case::osc_52("\u{1b}]52;c;aGk=\u{7}", "\\u{1b}]52;c;aGk=\\u{7}")]
    #[case::lone_carriage_return("a\rb", "a\\rb")]
    #[case::delete_and_c1("a\u{7f}b\u{9b}c", "a\\u{7f}b\\u{9b}c")]
    #[case::right_to_left_override("a\u{202e}b", "a\\u{202e}b")]
    #[case::isolate("a\u{2066}b", "a\\u{2066}b")]
    #[case::right_to_left_mark("a\u{200f}b", "a\\u{200f}b")]
    #[case::line_breaks_and_tabs("a\r\nb\tc\nd", "a\r\nb\tc\nd")]
    #[case::zero_width_space("a\u{200b}b", "a\u{200b}b")]
    fn printable_escapes_what_a_terminal_would_run(#[case] text: &str, #[case] expected: &str) {
        assert_eq!(printable(text), expected);
    }

    #[test]
    fn json_escapes_what_a_terminal_would_run() {
        let text = "a\u{7f}b\u{9b}c\u{202e}d\u{1b}e";
        let json = escaped_json(&serde_json::to_string(text).unwrap());

        assert_eq!(json, r#""a\u007fb\u009bc\u202ed\u001be""#);
        assert_eq!(serde_json::from_str::<String>(&json).unwrap(), text);
    }

    #[test]
    fn client_key_tells_apart_sessions_with_other_certificate_checks_or_baggage() {
        let info = |accept_invalid_certificates, baggage: Option<&str>| SessionInfo {
            session_id: "session".to_owned(),
            key: None,
            target: "targetless".to_owned(),
            namespace: None,
            context: Some("staging".to_owned()),
            operator_access: Some(SessionOperatorAccess {
                route: OperatorRoute::Kubeconfig {
                    files: Some("/home/user/.kube/config".to_owned()),
                },
                accept_invalid_certificates,
                baggage: baggage.map(str::to_owned),
            }),
            started_at: String::new(),
            mirrord_version: String::new(),
            is_operator: true,
            processes: Vec::new(),
            port_subscriptions: Vec::new(),
            config: serde_json::json!({}),
        };

        let key = |accept, baggage| ClientKey::new(&info(accept, baggage)).unwrap();
        let plain = key(None, None);

        assert_ne!(plain, key(Some(true), None));
        assert_ne!(plain, key(None, Some("user=a")));
        assert_eq!(plain, key(None, None));
    }

    #[test]
    fn client_key_refuses_a_session_that_reaches_the_operator_in_an_unknown_way() {
        let info: SessionInfo = serde_json::from_value(serde_json::json!({
            "session_id": "session",
            "target": "targetless",
            "operator_access": { "via": "something_newer" },
            "started_at": "",
            "mirrord_version": "",
            "is_operator": true,
            "config": {},
        }))
        .unwrap();

        assert_eq!(
            info.operator_access.clone().map(|access| access.route),
            Some(OperatorRoute::Unknown)
        );
        assert!(ClientKey::new(&info).is_err());
    }
}
