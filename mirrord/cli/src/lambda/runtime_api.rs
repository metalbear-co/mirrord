//! The subset of the Lambda Runtime API a runtime interface client uses, served to the user's
//! command on loopback.
//!
//! Invocations wait in arrival order and the runtime takes them one at a time with `/next`, as in
//! Lambda. Each one is answered through the [`oneshot`] its invocation request waits on, so a
//! request that gave up (its remaining time ran out) leaves a closed channel behind, and the
//! invocation is dropped instead of being delivered.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use tokio::sync::{Notify, oneshot};

/// One invocation, with what the runtime needs to build the handler's context.
#[derive(Debug)]
pub(super) struct Invocation {
    pub request_id: String,
    pub deadline: Instant,
    /// The deadline as Lambda reports it, in milliseconds since the Unix epoch.
    pub deadline_epoch_ms: u128,
    pub function_arn: String,
    pub trace_id: Option<String>,
    /// JSON, as the Runtime API carries it (the Invoke API carries it base64 encoded).
    pub client_context: Option<String>,
    pub cognito_identity: Option<String>,
    pub event: Bytes,
}

/// How an invocation ended.
#[derive(Debug, Clone)]
pub(super) enum Outcome {
    Response(Bytes),
    Error(FunctionError),
}

/// An error the runtime reported, for one invocation or for its initialization.
#[derive(Debug, Clone)]
pub(super) struct FunctionError {
    /// The runtime's `Lambda-Runtime-Function-Error-Type`.
    pub error_type: String,
    /// The runtime's error document.
    pub body: Bytes,
}

impl FunctionError {
    /// The error for an invocation whose remaining time ran out before the local runtime answered.
    pub(super) fn local_timeout(request_id: &str) -> Self {
        let body = serde_json::json!({
            "errorType": "Mirrord.LocalTimeout",
            "errorMessage": format!(
                "Invocation {request_id} timed out before the local runtime answered it"
            ),
        });

        Self {
            error_type: "Mirrord.LocalTimeout".to_owned(),
            body: body.to_string().into(),
        }
    }
}

struct Pending {
    invocation: Invocation,
    /// Runtime API (`/response`, `/error`, `/init/error`) --the invocation's [`Outcome`]--> the
    /// invocation request waiting in `invocation::handle`.
    reply_tx: oneshot::Sender<Outcome>,
}

#[derive(Default)]
struct Queue {
    queue: VecDeque<Pending>,
    in_flight: HashMap<String, oneshot::Sender<Outcome>>,
    /// Set once the runtime reports a failed initialization. Lambda fails every invocation in an
    /// environment whose initialization failed, and so does the adapter.
    init_error: Option<FunctionError>,
}

#[derive(Default)]
pub(crate) struct Invocations {
    state: Mutex<Queue>,
    queued: Notify,
}

impl Invocations {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.state
            .lock()
            .expect("the lock is never held across code that can panic")
    }

    /// Queues an invocation for the runtime, or fails it right away when the runtime failed to
    /// initialize.
    pub(super) fn enqueue(
        &self,
        invocation: Invocation,
    ) -> Result<oneshot::Receiver<Outcome>, FunctionError> {
        let mut state = self.lock();
        if let Some(init_error) = &state.init_error {
            return Err(init_error.clone());
        }

        // Invocations that gave up waiting would otherwise stay, with their payloads, for as long as
        // the runtime is busy or stopped in a debugger.
        state.queue.retain(|pending| !pending.reply_tx.is_closed());

        let (reply_tx, reply_rx) = oneshot::channel();
        state.queue.push_back(Pending {
            invocation,
            reply_tx,
        });
        self.queued.notify_one();

        Ok(reply_rx)
    }

    /// The next invocation still waiting for an answer, once there is one.
    async fn next(&self) -> Invocation {
        loop {
            {
                let mut state = self.lock();
                while let Some(Pending {
                    invocation,
                    reply_tx,
                }) = state.queue.pop_front()
                {
                    if reply_tx.is_closed() || invocation.deadline <= Instant::now() {
                        tracing::debug!(
                            request_id = invocation.request_id,
                            "Dropping an invocation nobody waits for anymore"
                        );
                        let _ = reply_tx.send(Outcome::Error(FunctionError::local_timeout(
                            &invocation.request_id,
                        )));
                        continue;
                    }

                    state
                        .in_flight
                        .insert(invocation.request_id.clone(), reply_tx);
                    return invocation;
                }
            }

            self.queued.notified().await;
        }
    }

    /// Answers an in-flight invocation. `false` when the runtime answers one it wasn't given.
    fn complete(&self, request_id: &str, outcome: Outcome) -> bool {
        let reply_tx = self.lock().in_flight.remove(request_id);

        match reply_tx {
            Some(reply_tx) => {
                // The invocation request may have given up on its remaining time already.
                let _ = reply_tx.send(outcome);
                true
            }
            None => false,
        }
    }

    /// Fails every invocation, queued or in flight, and every later one, with the runtime's
    /// initialization error.
    fn fail_init(&self, error: FunctionError) {
        let mut state = self.lock();
        let state = &mut *state;

        let queued = state.queue.drain(..).map(|pending| pending.reply_tx);
        let in_flight = state.in_flight.drain().map(|(_, reply_tx)| reply_tx);
        for reply_tx in queued.chain(in_flight) {
            let _ = reply_tx.send(Outcome::Error(error.clone()));
        }

        state.init_error = Some(error);
    }
}

pub(super) fn router(invocations: Arc<Invocations>) -> Router {
    Router::new()
        .route("/2018-06-01/runtime/invocation/next", get(next))
        .route(
            "/2018-06-01/runtime/invocation/{request_id}/response",
            post(response),
        )
        .route(
            "/2018-06-01/runtime/invocation/{request_id}/error",
            post(error),
        )
        .route("/2018-06-01/runtime/init/error", post(init_error))
        .with_state(invocations)
}

async fn next(State(invocations): State<Arc<Invocations>>) -> Response {
    let invocation = invocations.next().await;
    tracing::debug!(
        request_id = invocation.request_id,
        "Delivering an invocation to the local runtime"
    );

    let mut headers = HeaderMap::new();
    let mut insert = |name: &'static str, value: &str| match HeaderValue::from_str(value) {
        Ok(value) => {
            headers.insert(HeaderName::from_static(name), value);
        }
        Err(error) => tracing::debug!(name, %error, "Dropping an invalid Runtime API header"),
    };

    insert("lambda-runtime-aws-request-id", &invocation.request_id);
    insert(
        "lambda-runtime-deadline-ms",
        &invocation.deadline_epoch_ms.to_string(),
    );
    insert(
        "lambda-runtime-invoked-function-arn",
        &invocation.function_arn,
    );
    if let Some(trace_id) = &invocation.trace_id {
        insert("lambda-runtime-trace-id", trace_id);
    }
    if let Some(client_context) = &invocation.client_context {
        insert("lambda-runtime-client-context", client_context);
    }
    if let Some(cognito_identity) = &invocation.cognito_identity {
        insert("lambda-runtime-cognito-identity", cognito_identity);
    }

    (StatusCode::OK, headers, invocation.event).into_response()
}

async fn response(
    State(invocations): State<Arc<Invocations>>,
    Path(request_id): Path<String>,
    body: Bytes,
) -> Response {
    accepted(invocations.complete(&request_id, Outcome::Response(body)))
}

async fn error(
    State(invocations): State<Arc<Invocations>>,
    Path(request_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let error = FunctionError {
        error_type: error_type(&headers),
        body,
    };
    accepted(invocations.complete(&request_id, Outcome::Error(error)))
}

async fn init_error(
    State(invocations): State<Arc<Invocations>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let error = FunctionError {
        error_type: error_type(&headers),
        body,
    };

    // The developer's handler failing to load is the one failure here they have to act on, and
    // the runtime interface client doesn't always print it.
    eprintln!(
        "mirrord lambda runtime: the local runtime failed to initialize ({}): {}",
        error.error_type,
        String::from_utf8_lossy(&error.body)
    );
    invocations.fail_init(error);

    accepted(true)
}

/// The runtime's `Lambda-Runtime-Function-Error-Type`, or `Unhandled`, the type Lambda's Invoke
/// API reports for a runtime error, when it sends none.
fn error_type(headers: &HeaderMap) -> String {
    headers
        .get("lambda-runtime-function-error-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("Unhandled")
        .to_owned()
}

fn accepted(known: bool) -> Response {
    if known {
        (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({ "status": "OK" })),
        )
            .into_response()
    } else {
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "errorType": "InvalidRequestID",
                "errorMessage": "The request ID is not an invocation the runtime was given",
            })),
        )
            .into_response()
    }
}

/// The deadline for an invocation with `remaining` time left, both as an [`Instant`] and as Lambda
/// reports it to the runtime.
///
/// Built from the remaining time rather than the function's absolute deadline, so clock skew
/// between the execution environment and this machine doesn't matter.
pub(super) fn deadline(remaining: Duration) -> (Instant, u128) {
    let epoch_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .saturating_add(remaining)
        .as_millis();
    (Instant::now() + remaining, epoch_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn invocation(request_id: &str, remaining: Duration) -> Invocation {
        let (deadline, deadline_epoch_ms) = deadline(remaining);
        Invocation {
            request_id: request_id.to_owned(),
            deadline,
            deadline_epoch_ms,
            function_arn: "arn:aws:lambda:us-east-1:000000000000:function:test".to_owned(),
            trace_id: None,
            client_context: None,
            cognito_identity: None,
            event: Bytes::from_static(b"{}"),
        }
    }

    fn init_error() -> FunctionError {
        FunctionError {
            error_type: "Runtime.ImportModuleError".to_owned(),
            body: Bytes::from_static(b"{}"),
        }
    }

    #[tokio::test]
    async fn answers_the_invocation_it_delivered() {
        let invocations = Invocations::default();
        let reply_rx = invocations
            .enqueue(invocation("a", Duration::from_secs(60)))
            .unwrap();

        let next = invocations.next().await;
        assert_eq!(next.request_id, "a");
        assert!(invocations.complete("a", Outcome::Response(Bytes::from_static(b"42"))));

        let Outcome::Response(result) = reply_rx.await.unwrap() else {
            panic!("expected a result");
        };
        assert_eq!(result, Bytes::from_static(b"42"));
    }

    #[tokio::test]
    async fn rejects_an_answer_for_an_invocation_it_did_not_deliver() {
        let invocations = Invocations::default();
        assert!(!invocations.complete("unknown", Outcome::Response(Bytes::new())));
    }

    /// An invocation whose time ran out while it waited is answered with the local timeout, not
    /// delivered, even while its request still waits.
    #[tokio::test]
    async fn skips_an_expired_invocation() {
        let invocations = Invocations::default();
        let expired_rx = invocations
            .enqueue(invocation("expired", Duration::ZERO))
            .unwrap();
        let _live_rx = invocations
            .enqueue(invocation("live", Duration::from_secs(60)))
            .unwrap();

        assert_eq!(invocations.next().await.request_id, "live");
        let Outcome::Error(error) = expired_rx.await.unwrap() else {
            panic!("expected the local timeout");
        };
        assert_eq!(error.error_type, "Mirrord.LocalTimeout");
    }

    /// An invocation whose request gave up is neither delivered nor kept with its payload.
    #[tokio::test]
    async fn drops_an_invocation_nobody_waits_for() {
        let invocations = Invocations::default();
        drop(
            invocations
                .enqueue(invocation("abandoned", Duration::from_secs(60)))
                .unwrap(),
        );
        let _live_rx = invocations
            .enqueue(invocation("live", Duration::from_secs(60)))
            .unwrap();

        assert_eq!(invocations.lock().queue.len(), 1);
        assert_eq!(invocations.next().await.request_id, "live");
    }

    #[tokio::test]
    async fn fails_every_invocation_after_a_failed_init() {
        let invocations = Invocations::default();
        let in_flight_rx = invocations
            .enqueue(invocation("in-flight", Duration::from_secs(60)))
            .unwrap();
        invocations.next().await;
        let queued_rx = invocations
            .enqueue(invocation("queued", Duration::from_secs(60)))
            .unwrap();

        invocations.fail_init(init_error());

        for reply_rx in [in_flight_rx, queued_rx] {
            let Outcome::Error(error) = reply_rx.await.unwrap() else {
                panic!("expected the init error");
            };
            assert_eq!(error.error_type, "Runtime.ImportModuleError");
        }
        let later = invocations.enqueue(invocation("later", Duration::from_secs(60)));
        assert!(matches!(later, Err(error) if error.error_type == "Runtime.ImportModuleError"));
    }
}
