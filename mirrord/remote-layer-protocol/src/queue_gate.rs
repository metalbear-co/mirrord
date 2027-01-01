//! The exchange that gives an application its queue addresses before its code starts.
//!
//! When the task definition declares queues that developers may split
//! (`MIRRORD_REMOTE_SPLIT_QUEUES`), the bootstrap holds the application before `main` until the
//! workload companion knows which queue each variable should name. The exchange is one line at a
//! time over a stream socket of its own, in the format of [`GateMessage`](crate::GateMessage): the
//! companion writes any number of [`QueueGateMessage::Set`] lines and then
//! [`QueueGateMessage::Start`], and the bootstrap answers with [`QueueGateAck::Applied`]. A reader
//! skips a line it doesn't know.
//!
//! The bootstrap applies the lines only once it read `start`, so a first exchange that breaks off
//! leaves the application with the addresses of its task definition, never with half of them.
//!
//! A bootstrap that can start the application again writes [`QueueGateAck::Restarts`] before the
//! first [`QueueGateAck::Applied`], and keeps the connection. Each further exchange on it then has
//! the bootstrap start a second application with the addresses of that exchange alone, and stop the
//! running one once the second is up: a variable that isn't set has its value of the task
//! definition. An exchange that breaks off before `start`, or whose application doesn't come up,
//! leaves the running application as it is. In the second case the bootstrap closes the
//! connection.

use std::{fmt, str::FromStr, time::Duration};

use crate::UnknownGateLine;

/// Environment variable carrying the path of the queue gate's Unix socket, set by the bootstrap
/// for the workload companion. Without it, nothing holds the application.
pub const QUEUE_GATE_SOCKET_ENV: &str = "MIRRORD_REMOTE_QUEUE_GATE_SOCKET";

/// How long the application waits for its queue addresses, counted by the bootstrap from when it
/// takes the companion's connection. Past it, the application starts with those of its task
/// definition. Before, the bootstrap waits as long at most for the companion to connect.
pub const QUEUE_GATE_TIMEOUT: Duration = Duration::from_secs(5);

/// How much earlier than the bootstrap the companion gives up, so that what it wrote always
/// reaches a bootstrap that still waits for it.
pub const QUEUE_GATE_MARGIN: Duration = Duration::from_secs(1);

/// One line the workload companion writes to the bootstrap over [`QUEUE_GATE_SOCKET_ENV`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueGateMessage {
    /// The application gets `value` for the environment variable `name`.
    Set { name: String, value: String },
    /// Nothing more follows, and the application can start.
    Start,
}

impl QueueGateMessage {
    /// A [`Self::Set`], or [`None`] when the variable can't be written as one line or can't be
    /// part of an environment.
    pub fn set(name: &str, value: &str) -> Option<Self> {
        let writable = |text: &str| !text.contains(['\n', '\r', '\0']);
        let valid_name = !name.is_empty() && !name.contains('=') && writable(name);
        (valid_name && writable(value)).then(|| Self::Set {
            name: name.to_owned(),
            value: value.to_owned(),
        })
    }
}

/// The text of the message, without a line ending, which the writer adds.
impl fmt::Display for QueueGateMessage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Set { name, value } => write!(formatter, "set {name}={value}"),
            Self::Start => formatter.write_str("start"),
        }
    }
}

/// Reads the text of one message, from which the reader removed the line ending.
impl FromStr for QueueGateMessage {
    type Err = UnknownGateLine;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text == "start" {
            return Ok(Self::Start);
        }
        text.strip_prefix("set ")
            .and_then(|assignment| assignment.split_once('='))
            .and_then(|(name, value)| Self::set(name, value))
            .ok_or(UnknownGateLine)
    }
}

/// One line the bootstrap writes to the workload companion over [`QUEUE_GATE_SOCKET_ENV`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueGateAck {
    /// The application's environment has every address the companion sent.
    ///
    /// Without it in the first exchange, the companion has to take the application for one that
    /// reads the queues of its task definition: a `start` written just as the bootstrap gave up
    /// stays unread. In a further exchange it says that an application with the new addresses runs
    /// and the one before it has ended.
    Applied,
    /// The bootstrap stays with the application, and takes further exchanges on this connection.
    Restarts,
}

/// The text of the message, without a line ending, which the writer adds.
impl fmt::Display for QueueGateAck {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Applied => formatter.write_str("applied"),
            Self::Restarts => formatter.write_str("restarts"),
        }
    }
}

impl FromStr for QueueGateAck {
    type Err = UnknownGateLine;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "applied" => Ok(Self::Applied),
            "restarts" => Ok(Self::Restarts),
            _ => Err(UnknownGateLine),
        }
    }
}
