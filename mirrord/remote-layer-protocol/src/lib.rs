use std::{ffi::OsStr, fmt, net::SocketAddr, str::FromStr, time::Duration};

use bincode::{Decode, Encode};
pub use queue_gate::{
    QUEUE_GATE_MARGIN, QUEUE_GATE_SOCKET_ENV, QUEUE_GATE_TIMEOUT, QueueGateAck, QueueGateMessage,
};

mod queue_gate;

/// Environment variable used by the remote layer and workload companion to exchange accepted
/// sockets over the connection handoff socket.
pub const CONNECTION_HANDOFF_SOCKET_ENV: &str = "MIRRORD_REMOTE_HANDOFF_SOCKET";

/// Environment variable carrying the path of the admission gate's Unix socket, set by the
/// bootstrap for the workload companion.
///
/// A task opted in to admission holds its application before `main`, in the bootstrap, until it
/// knows whether a developer replaces the task. The bootstrap binds this socket (a stream socket)
/// before it spawns the companion, and the companion connects to it. The exchange goes both ways,
/// one line at a time: the companion writes [`GateMessage`] lines, first the sessions-manager's
/// verdict, and for a replaced task, later the exit code; the bootstrap answers
/// [`GateMessage::Replace`] with [`GateAck::Held`]. Without the variable the companion doesn't
/// gate the task, and the application starts as it would without admission.
pub const ADMISSION_SOCKET_ENV: &str = "MIRRORD_REMOTE_ADMISSION_SOCKET";

/// Environment variable carrying how long, in whole seconds, a task opted in to admission waits
/// for a verdict, counted from the companion connecting to [`ADMISSION_SOCKET_ENV`]. When it's
/// missing or isn't a number of seconds, the wait is [`DEFAULT_ADMISSION_TIMEOUT`].
///
/// The bootstrap starts the application once the wait is over without a verdict. The companion
/// reads the same variable and gives up a second earlier, closing the socket, so that a verdict
/// can't reach the bootstrap after it started the application. With 0 or 1, the companion gives
/// up as soon as it connects, so the task always runs its own code and can't be replaced.
///
/// For the two deadlines to keep that order, the bootstrap:
///
/// - counts its wait from `accept()` returning the companion's connection, which is never earlier
///   than the companion connecting, and bounds the wait for `accept()` itself separately;
/// - on every path that lets the application start (`continue`, the wait running out, the end of
///   the stream, a read error), closes the stream, and closes and unlinks the listener, before the
///   application starts, so that no verdict can reach it afterwards;
/// - reads the value with [`admission_timeout`], as the companion does.
pub const ADMISSION_TIMEOUT_ENV: &str = "MIRRORD_REMOTE_ADMISSION_TIMEOUT";

/// The wait for a verdict when [`ADMISSION_TIMEOUT_ENV`] doesn't set one.
pub const DEFAULT_ADMISSION_TIMEOUT: Duration = Duration::from_secs(5);

/// The admission timeout for `value`, the value of [`ADMISSION_TIMEOUT_ENV`]: whole seconds,
/// parsed as a `u64`.
///
/// A missing value gives [`DEFAULT_ADMISSION_TIMEOUT`]. So does an invalid one, with a warning.
/// The bootstrap and the companion both read the variable with this, so that they agree on the
/// deadline.
pub fn admission_timeout(value: Option<&OsStr>) -> Duration {
    let Some(value) = value else {
        return DEFAULT_ADMISSION_TIMEOUT;
    };
    let value = value.to_string_lossy();

    match value.parse::<u64>() {
        Ok(seconds) => Duration::from_secs(seconds),
        Err(error) => {
            tracing::warn!(
                %error,
                %value,
                default_seconds = DEFAULT_ADMISSION_TIMEOUT.as_secs(),
                "Invalid {ADMISSION_TIMEOUT_ENV}, using the default"
            );
            DEFAULT_ADMISSION_TIMEOUT
        }
    }
}

/// Environment variable carrying the PID of the application process the bootstrap runs in, set
/// by the bootstrap for the workload companion.
///
/// The companion reads the application's command line from `/proc/<pid>/cmdline`, so a developer
/// can start a local process with the task's own arguments.
pub const APP_PID_ENV: &str = "MIRRORD_REMOTE_APP_PID";

/// Name of the variable that carries the application's command line, `argv[0]` included, as a
/// JSON array of strings, in the environment the workload companion serves to clients.
///
/// The companion reads it from `/proc/<pid>/cmdline` for the PID in [`APP_PID_ENV`] when it
/// starts, which is before the bootstrap lets the application's `main` run. It replaces bytes
/// that aren't UTF-8. The task's own environment never has the variable. The arguments can carry
/// secrets, so nothing logs them.
///
/// When the companion can't serve the command line, for example because its value would be longer
/// than [`APP_ARGV_MAX_LEN`], it serves [`APP_ARGV_ERROR_ENV`] instead.
pub const APP_ARGV_ENV: &str = "MIRRORD_REMOTE_ARGV";

/// Name of the variable that says why the workload companion serves no [`APP_ARGV_ENV`], in the
/// environment it serves to clients. The value is a message for the developer, which never quotes
/// the arguments.
///
/// A client that finds neither variable talks to a companion that predates them.
pub const APP_ARGV_ERROR_ENV: &str = "MIRRORD_REMOTE_ARGV_ERROR";

/// The longest value of [`APP_ARGV_ENV`] the workload companion serves, in bytes.
///
/// A CLI that predates the variable doesn't remove it from the environment it starts the local
/// process with, and Linux refuses an `execve` with `E2BIG` when one `NAME=value` string is
/// longer than `MAX_ARG_STRLEN` (128 KiB). Half of that keeps the variable well clear of it, and
/// of the limit on the whole of the arguments and environment.
pub const APP_ARGV_MAX_LEN: usize = 64 * 1024;

/// The exit code of a replaced task whose developer session was lost before it reported the
/// local process's exit code.
///
/// Above the codes of processes killed by a signal (`128 + signal`, at most 192 on Linux), which a
/// replaced task also ends with, so a job definition can tell a lost session apart, for example
/// to retry the job with `evaluateOnExit` in AWS Batch.
pub const LOST_SESSION_EXIT_CODE: u8 = 214;

/// How long the workload companion keeps a held task without an owner connection before it ends
/// the task with [`LOST_SESSION_EXIT_CODE`]. `mirrord up` tries to open an owner connection again,
/// and to deliver an exit code, for as long.
///
/// Long enough for the owner connection to come back after a network blip or a quick operator
/// restart. A restart that takes longer, for example one that pulls a new image, ends the task as
/// lost: the grace is also how long a task stays blocked after a killed `mirrord up`.
pub const LOST_SESSION_GRACE: Duration = Duration::from_secs(30);

/// How often `mirrord up` pings the workload companion on an owner connection of a replaced task.
pub const OWNER_PING_INTERVAL: Duration = Duration::from_secs(10);

/// How long the workload companion waits for any message on an owner connection before it closes
/// it: three missed [`OWNER_PING_INTERVAL`]s.
///
/// A connection can go silent without closing, for example when the developer's laptop sleeps,
/// and the relay between the two sides doesn't notice. Without this limit, such a connection
/// would keep the task held until TCP gives up.
pub const OWNER_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// The exit code a replaced task ends with for the local process's exit status `status`.
///
/// A status outside `0..=255` becomes 1. `_exit` keeps only the low 8 bits of its argument, and
/// on Windows `ExitStatus::code()` can be 256 or an NTSTATUS, so truncating could end a failed
/// local process's task as a success. Only the workload companion applies it, to the code a
/// client reported: `mirrord up` reports the local process's code as it is.
pub fn gate_exit_code(status: i32) -> u8 {
    u8::try_from(status).unwrap_or(1)
}

/// One line the workload companion writes to the bootstrap over [`ADMISSION_SOCKET_ENV`].
///
/// The line format is plain text, one message per line, in both directions. The companion writes
/// `continue`, `replace` or `exit <code>`, with the code in `0..=255`. The bootstrap writes one
/// line, `held` ([`GateAck::Held`]), as its answer to `replace`. The format is extensible: a reader
/// skips a line it doesn't know and keeps reading. What ends the wait doesn't change with that:
/// before a verdict, a timeout or the end of the stream lets the application start (failing
/// open), and after `replace`, the end of the stream ends the task with
/// [`LOST_SESSION_EXIT_CODE`].
///
/// The companion treats the task as replaced only once it read `held`. A `replace` written just
/// as the bootstrap gave up could otherwise sit unread in the socket while the application runs,
/// and the task would run both its own code and the developer's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateMessage {
    /// The task runs its own code. The bootstrap loads the remote layer and lets the application
    /// start, and the companion sends nothing more.
    Continue,
    /// A developer's local process runs in place of the task: the application never starts, the
    /// bootstrap answers with [`GateAck::Held`], and then waits without a deadline for
    /// [`Self::Exit`].
    Replace,
    /// Ends a replaced task with this exit code, the local process's (see [`gate_exit_code`]) or
    /// [`LOST_SESSION_EXIT_CODE`].
    Exit(u8),
}

/// The text of the message, without a line ending, which the writer adds.
impl fmt::Display for GateMessage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Continue => formatter.write_str("continue"),
            Self::Replace => formatter.write_str("replace"),
            Self::Exit(code) => write!(formatter, "exit {code}"),
        }
    }
}

/// Reads the text of one message. The reader trims the line ending and any other whitespace first.
impl FromStr for GateMessage {
    type Err = UnknownGateLine;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "continue" => Ok(Self::Continue),
            "replace" => Ok(Self::Replace),
            text => text
                .strip_prefix("exit ")
                .and_then(|code| code.parse().ok())
                .map(Self::Exit)
                .ok_or(UnknownGateLine),
        }
    }
}

/// A line of the admission gate or of the [queue gate](queue_gate) that isn't a message this
/// version knows, which includes an `exit` whose code isn't in `0..=255`. The reader skips such a
/// line, as the line format allows newer writers to add messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnknownGateLine;

impl fmt::Display for UnknownGateLine {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("not a gate message this version knows")
    }
}

impl std::error::Error for UnknownGateLine {}

/// One line the bootstrap writes to the workload companion over [`ADMISSION_SOCKET_ENV`], in the
/// line format of [`GateMessage`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateAck {
    /// The bootstrap's answer to [`GateMessage::Replace`]: it read it before giving up, and the
    /// application won't start.
    ///
    /// The bootstrap writes it as soon as it reads `replace`. The companion waits for it without a
    /// deadline, and gives the task to the developer only once it comes. When the stream ends
    /// first, the bootstrap gave up waiting, and the companion withdraws the task from the
    /// developer's session. A bootstrap that wrote `held` and then reads the end of the stream
    /// ends the task with [`LOST_SESSION_EXIT_CODE`], as for any end of the stream after
    /// `replace`.
    Held,
}

/// The text of the message, without a line ending, which the writer adds.
impl fmt::Display for GateAck {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Held => formatter.write_str("held"),
        }
    }
}

/// Reads the text of one message. The reader trims the line ending and any other whitespace first.
impl FromStr for GateAck {
    type Err = UnknownGateLine;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "held" => Ok(Self::Held),
            _ => Err(UnknownGateLine),
        }
    }
}

/// Environment variable carrying the path of the remote layer library, published by the bootstrap
/// before it loads the layer.
///
/// The layer reads it once at load time, so its `execve` hook can put the layer back on
/// `LD_PRELOAD` for a child started with an environment that doesn't list it.
pub const REMOTE_LAYER_PATH_ENV: &str = "MIRRORD_REMOTE_LAYER_PATH";

/// Environment variable with which the bootstrap has the remote layer make every port that the
/// application binds shareable (`SO_REUSEPORT`), by setting it to anything.
///
/// The bootstrap sets it for an application that it may replace by starting a second one next to
/// it. The second one binds the same ports, which the kernel only allows when the sockets of both
/// were made so before they were bound.
pub const SHARE_PORTS_ENV: &str = "MIRRORD_REMOTE_SHARE_PORTS";

/// Metadata sent alongside a transferred accepted socket fd on the connection handoff side channel.
#[derive(Encode, Decode, Debug, Eq, PartialEq, Hash, Clone)]
pub struct ConnectionHandoffRequest {
    /// Stable identifier for the accepted socket origin record.
    pub accept_id: u64,
    /// Address of the listener that accepted the connection.
    pub listener_address: SocketAddr,
    /// Address of the accepted socket on the local host.
    pub local_address: SocketAddr,
    /// Address of connection peer.
    pub peer_address: SocketAddr,
}

/// Verdict sent over the connection handoff side channel.
#[derive(Encode, Decode, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionHandoffVerdict {
    /// The workload-companion agent does not want to take this accepted connection, so the layer
    /// keeps the original accepted socket and falls back to local handling.
    Rejected,
    /// The workload-companion agent accepted the connection and created a local placeholder
    /// listener at this address. The layer should connect a replacement placeholder socket here
    /// and return that fd to the application instead of the original accepted socket fd.
    Accepted { placeholder_address: SocketAddr },
}

/// Response to a connection handoff request.
#[derive(Encode, Decode, Debug, Clone, PartialEq, Eq)]
pub struct ConnectionHandoffResponse {
    /// Identifier of the accepted socket origin record.
    pub accept_id: u64,
    /// Final workload-companion agent verdict for this accepted socket.
    pub verdict: ConnectionHandoffVerdict,
    /// Address of the listener that accepted the connection.
    pub listener_address: SocketAddr,
    /// Address of the accepted socket on the local host.
    pub local_address: SocketAddr,
    /// Address of connection peer.
    pub peer_address: SocketAddr,
}

#[cfg(test)]
mod tests {
    use std::{ffi::OsStr, time::Duration};

    use super::{DEFAULT_ADMISSION_TIMEOUT, admission_timeout};

    #[test]
    fn admission_timeout_from_the_environment() {
        assert_eq!(admission_timeout(None), DEFAULT_ADMISSION_TIMEOUT);
        assert_eq!(DEFAULT_ADMISSION_TIMEOUT, Duration::from_secs(5));
        assert_eq!(
            admission_timeout(Some(OsStr::new("12"))),
            Duration::from_secs(12)
        );
        assert_eq!(admission_timeout(Some(OsStr::new("0"))), Duration::ZERO);
        assert_eq!(
            admission_timeout(Some(OsStr::new(&u64::MAX.to_string()))),
            Duration::from_secs(u64::MAX)
        );
        for invalid in ["", "1.5", "-1", "5s", "18446744073709551616"] {
            assert_eq!(
                admission_timeout(Some(OsStr::new(invalid))),
                DEFAULT_ADMISSION_TIMEOUT,
                "{invalid}"
            );
        }
    }
}
