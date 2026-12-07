#![cfg(unix)]

use std::{fmt, net::SocketAddr, str::FromStr};

use bincode::{Decode, Encode};

/// Environment variable used by the remote layer and workload companion to exchange accepted
/// sockets over the connection handoff socket.
pub const CONNECTION_HANDOFF_SOCKET_ENV: &str = "MIRRORD_REMOTE_HANDOFF_SOCKET";

/// Environment variable carrying the path of the admission gate's Unix socket, set by the
/// bootstrap for the workload companion.
///
/// A task opted in to admission holds its application before `main`, in the bootstrap, until it
/// knows whether a developer replaces the task. The bootstrap binds this socket before it spawns
/// the companion, and the companion connects to it and writes [`GateMessage`] lines: first the
/// sessions-manager's verdict, and for a replaced task, later the exit code. Without the variable
/// the companion doesn't gate the task, and the application starts as it would without
/// admission.
pub const ADMISSION_SOCKET_ENV: &str = "MIRRORD_REMOTE_ADMISSION_SOCKET";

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

/// The exit code a replaced task ends with for the local process's exit status `status`.
///
/// A status outside `0..=255` becomes 1. `_exit` keeps only the low 8 bits of its argument, and
/// on Windows `ExitStatus::code()` can be 256 or an NTSTATUS, so truncating could end a failed
/// local process's task as a success. Shared by `mirrord up`, which reports the status, and the
/// workload companion, which relays it, so both apply one rule.
pub fn gate_exit_code(status: i32) -> u8 {
    u8::try_from(status).unwrap_or(1)
}

/// One line the workload companion writes to the bootstrap over [`ADMISSION_SOCKET_ENV`].
///
/// The line format is plain text, one message per line: `continue`, `replace` or
/// `exit <code>`, with the code in `0..=255`. The format is extensible: a reader skips a line it
/// doesn't know and keeps reading. What ends the wait doesn't change with that: before a verdict,
/// a timeout or the end of the stream lets the application start (failing open), and after
/// `replace`, the end of the stream ends the task with [`LOST_SESSION_EXIT_CODE`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateMessage {
    /// The task runs its own code. The bootstrap loads the remote layer and lets the application
    /// start, and the companion sends nothing more.
    Continue,
    /// A developer's local process runs in place of the task: the application never starts, and
    /// the bootstrap waits without a deadline for [`Self::Exit`].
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

/// A line of the admission gate that isn't a message this version knows, which includes an `exit`
/// whose code isn't in `0..=255`. The reader skips such a line, as the line format allows newer
/// writers to add messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnknownGateLine;

impl fmt::Display for UnknownGateLine {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("not an admission gate message this version knows")
    }
}

impl std::error::Error for UnknownGateLine {}

/// Environment variable carrying the path of the remote layer library, published by the bootstrap
/// before it loads the layer.
///
/// The layer reads it once at load time, so its `execve` hook can put the layer back on
/// `LD_PRELOAD` for a child started with an environment that doesn't list it.
pub const REMOTE_LAYER_PATH_ENV: &str = "MIRRORD_REMOTE_LAYER_PATH";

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
