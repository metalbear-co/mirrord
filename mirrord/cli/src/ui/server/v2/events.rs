//! Cross-session interception events, served under `/api/v2/operator/events`.
//!
//! The operator streams every session at once when asked for no particular key, so this is one
//! upstream stream forwarded as one SSE response, payloads verbatim.

use std::{future::Future, time::Duration};

use axum::{
    extract::{Query, State},
    response::{Response, sse},
};
use futures::{Stream, StreamExt};
use mirrord_operator::crd::NewOperatorFeature;
use serde::{Deserialize, Serialize};
use tracing::warn;

use super::{
    AppState, OperatorFetchError, OperatorStatusSummary, cached_client_for, client_key,
    fetch_operator,
};
use crate::{
    subscribe::{EventStreamOptions, operator_event_stream},
    ui::server::{SseSender, daemon_login, sse_channel, sse_response},
};

/// How long to wait before reading the operator again, after a read failed or a stream ended.
const RETRY_INTERVAL: Duration = Duration::from_secs(5);

/// How often an open stream reads the active login again, so a `mirrord login` to another
/// operator or a `mirrord logout` moves the feed within this long.
const LOGIN_CHECK_INTERVAL: Duration = Duration::from_secs(2);

/// Name of the SSE event carrying [`Reachability`].
const STATUS_EVENT: &str = "status";

/// Whether the operator can be read for a context, and whether it can serve this view.
#[derive(PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Reachability {
    available: bool,

    /// Whether the operator advertises [`NewOperatorFeature::SubscribeEventOptions`].
    supported: bool,

    /// The installed operator version.
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

impl Reachability {
    fn of(operator: &Result<OperatorStatusSummary, OperatorFetchError>) -> Self {
        match operator {
            Ok(operator) => Self {
                available: true,
                supported: operator
                    .supported_features
                    .contains(&NewOperatorFeature::SubscribeEventOptions),
                version: Some(operator.version.clone()),
                reason: None,
            },
            Err(error) => Self {
                available: false,
                supported: false,
                version: None,
                reason: Some(error.to_string()),
            },
        }
    }
}

/// Query for [`operator_events_sse`].
#[derive(Deserialize)]
pub(super) struct EventsQuery {
    /// Context to stream from. Absent means the kubeconfig's current context.
    pub context: Option<String>,

    /// Also deliver queue messages that matched no session's filter.
    #[serde(default)]
    pub unmatched: bool,

    /// The namespace whose events to stream. Absent means every namespace that the kube user may
    /// see.
    pub namespace: Option<String>,
}

/// Serves `GET /api/v2/operator/events`, streaming every live session's interception events for
/// `context`, in `namespace` when the query names one.
pub(super) async fn operator_events_sse(
    State(state): State<AppState>,
    Query(query): Query<EventsQuery>,
) -> Response {
    let (tx, rx) = sse_channel();

    tokio::spawn(forward(state, query, tx));

    sse_response(rx)
}

/// Reports reachability whenever it changes and forwards the operator's events, reopening the
/// stream when it ends, until the subscriber goes away. A stream ended by a login change reopens
/// at once, for the operator the daemon reaches now, and reports its reachability again even when
/// it reads the same, so the page learns the feed moved.
async fn forward(state: AppState, query: EventsQuery, tx: SseSender) {
    let context = query.context.as_deref();
    let mut reported = None;

    loop {
        let status = Reachability::of(&fetch_operator(&state, context).await);
        let supported = status.supported;

        if reported.as_ref() != Some(&status) {
            let event = sse::Event::default()
                .event(STATUS_EVENT)
                .json_data(&status)
                .expect("reachability serialization cannot fail");

            if tx.send(Ok(event)).await.is_err() {
                return;
            }

            reported = Some(status);
        }

        let end = if supported {
            stream_events(&state, &query, &tx).await
        } else {
            StreamEnd::Ended
        };

        match end {
            StreamEnd::SubscriberGone => return,
            StreamEnd::IdentityChanged => {
                reported = None;
                continue;
            }
            StreamEnd::Ended => {}
        }

        tokio::select! {
            _ = tokio::time::sleep(RETRY_INTERVAL) => {}
            _ = tx.closed() => return,
        }
    }
}

/// Why [`stream_events`] stopped.
#[derive(Debug, PartialEq, Eq)]
enum StreamEnd {
    /// The browser went away.
    SubscriberGone,
    /// The stream could not open, failed, or the operator closed it.
    Ended,
    /// The active login, or the context the client was built for, is no longer the one the
    /// stream was opened with.
    IdentityChanged,
}

/// Forwards the events of every session in `query.namespace` (every namespace when it's absent)
/// until the operator closes the stream, the subscriber disconnects, or the login the stream was opened with stops being the active one (see
/// [`identity_changed`]). The client and the key that later reads are compared against come
/// from the same read of the login.
async fn stream_events(state: &AppState, query: &EventsQuery, tx: &SseSender) -> StreamEnd {
    let context = query.context.as_deref();
    let login = match daemon_login().await {
        Ok(login) => login,
        Err(error) => {
            warn!(?context, %error, "failed to read the login for the event stream");
            return StreamEnd::Ended;
        }
    };
    let opened_with = client_key(login.as_ref(), context).await;
    let client = match cached_client_for(state, login, context).await {
        Ok(client) => client,
        Err(error) => {
            warn!(?context, %error, "failed to build a kube client for the event stream");
            return StreamEnd::Ended;
        }
    };
    let options = EventStreamOptions {
        session_key_field: true,
        unmatched: query.unmatched,
    };
    let namespace = query.namespace.as_deref();
    let events = match operator_event_stream(&client, None, namespace, options).await {
        Ok(events) => events,
        Err(error) => {
            warn!(?context, %error, "failed to open the operator event stream");
            return StreamEnd::Ended;
        }
    };

    pump(events, tx, identity_changed(opened_with, context)).await
}

/// Resolves once the key [`client_key`] gives for the active login and `context` differs from
/// `opened_with`, checked every [`LOGIN_CHECK_INTERVAL`]. A login that can no longer be read
/// (expired, or `auth.json` unreadable) counts as a change: the stream's identity is no longer the
/// one the daemon would use.
async fn identity_changed(opened_with: Option<String>, context: Option<&str>) {
    let mut interval = tokio::time::interval(LOGIN_CHECK_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The first tick fires at once, and the key was read just now.
    interval.tick().await;
    loop {
        interval.tick().await;
        let Ok(login) = daemon_login().await else {
            return;
        };
        if client_key(login.as_ref(), context).await != opened_with {
            return;
        }
    }
}

/// Sends each payload of `events` to the subscriber until one side ends or `identity_changed`
/// resolves.
async fn pump(
    events: impl Stream<Item = std::io::Result<String>>,
    tx: &SseSender,
    identity_changed: impl Future<Output = ()>,
) -> StreamEnd {
    let mut events = std::pin::pin!(events);
    let mut identity_changed = std::pin::pin!(identity_changed);

    loop {
        let payload = tokio::select! {
            payload = events.next() => payload,
            _ = tx.closed() => return StreamEnd::SubscriberGone,
            () = &mut identity_changed => return StreamEnd::IdentityChanged,
        };

        match payload {
            Some(Ok(payload)) => {
                if tx
                    .send(Ok(sse::Event::default().data(payload)))
                    .await
                    .is_err()
                {
                    return StreamEnd::SubscriberGone;
                }
            }
            Some(Err(error)) => {
                warn!(%error, "the operator event stream failed");
                return StreamEnd::Ended;
            }
            None => return StreamEnd::Ended,
        }
    }
}

#[cfg(test)]
mod tests {
    use futures::stream;

    use super::*;

    /// A login change ends the open stream even while the old operator keeps it open with no
    /// events, so the feed reopens for the operator the daemon reaches now.
    #[tokio::test]
    async fn a_login_change_ends_a_quiet_stream() {
        let (tx, _rx) = sse_channel();

        let end = pump(stream::pending(), &tx, std::future::ready(())).await;

        assert_eq!(end, StreamEnd::IdentityChanged);
    }

    /// While the login stays the same, the old operator's events reach the page, and the end of
    /// its stream is reported as such.
    #[tokio::test]
    async fn events_flow_while_the_login_stays() {
        let (tx, mut rx) = sse_channel();
        let events = stream::iter([Ok("one".to_owned()), Ok("two".to_owned())]);

        let end = pump(events, &tx, std::future::pending()).await;

        assert_eq!(end, StreamEnd::Ended);
        assert!(rx.recv().await.is_some());
        assert!(rx.recv().await.is_some());
    }

    /// A browser that went away ends the stream without waiting for the operator.
    #[tokio::test]
    async fn a_closed_page_ends_the_stream() {
        let (tx, rx) = sse_channel();
        drop(rx);

        let end = pump(stream::pending(), &tx, std::future::pending()).await;

        assert_eq!(end, StreamEnd::SubscriberGone);
    }
}
