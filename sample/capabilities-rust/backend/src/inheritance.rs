//! Endpoints that hand the request's connection, or the server's listener, to a child process, so
//! the ECS demo E2E suite can check that remote-layer keeps working across `fork` and `exec`.
//!
//! The workload companion takes every connection the deployed backend accepts and hands the
//! application a placeholder socket connected to itself instead. remote-layer makes
//! `getsockname`/`getpeername` on a placeholder report the original connection's addresses, so a
//! child that inherits one only reports them if remote-layer is loaded in it and still tracks the
//! placeholder. A child that inherits the listener only hands its connections to the companion if
//! remote-layer is loaded in it.
//!
//! Each endpoint answers with what the child observed next to what this process observed, and
//! closes the connection afterwards, so every request reaches the server on a new connection.

use std::{
    fs,
    io::{self, Read, Write},
    mem::ManuallyDrop,
    net::{SocketAddr, TcpListener as StdTcpListener, TcpStream as StdTcpStream},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::process::CommandExt,
    },
    process::{self, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    Json,
    extract::{ConnectInfo, Query, State, connect_info::Connected},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    serve::{IncomingStream, Listener},
};
use serde::{Deserialize, Serialize};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{Mutex, watch},
};

use crate::AppState;

/// First argument that makes the binary run [`report_socket_child`] instead of the server.
const REPORT_SOCKET_COMMAND: &str = "__report-socket";

/// First argument that makes the binary run [`serve_listener_child`] instead of the server.
const SERVE_LISTENER_COMMAND: &str = "__serve-listener";

/// Most re-execs a `/sockets/exec` child may chain before reporting.
const MAX_HOPS: u8 = 4;

/// How long a listener child may run when the request doesn't say.
const DEFAULT_LISTENER_DEADLINE_SECS: u64 = 10;

/// What a process observes about an inherited connection.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct SocketReport {
    pid: u32,
    /// `getsockname` of the connection.
    local: SocketAddr,
    /// `getpeername` of the connection.
    peer: SocketAddr,
    /// Whether remote-layer is mapped into the reporting process.
    remote_layer_loaded: bool,
}

/// The same connection, as this process and a child that inherited it observe it.
#[derive(Debug, Serialize)]
pub(crate) struct InheritedReport {
    parent: SocketReport,
    child: SocketReport,
}

#[derive(Debug, Serialize)]
pub(crate) struct ListenerChild {
    pid: u32,
}

/// Which environment a child is started with.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ChildEnv {
    /// No environment at all, as with `env -i`: only remote-layer's `execve` hook can keep the
    /// layer loaded in the child.
    #[default]
    Clear,
    /// This process's environment, which already preloads remote-layer.
    Inherit,
}

impl ChildEnv {
    fn as_str(self) -> &'static str {
        match self {
            Self::Clear => "clear",
            Self::Inherit => "inherit",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "clear" => Some(Self::Clear),
            "inherit" => Some(Self::Inherit),
            _ => None,
        }
    }
}

/// How a child is started.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Via {
    /// The standard library's default, which uses `posix_spawn` on glibc, so remote-layer's
    /// `execve` hook runs in a `vfork` child.
    #[default]
    Spawn,
    /// `fork` followed by `execve`, forced by installing a `pre_exec` callback.
    Fork,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ExecQuery {
    #[serde(default)]
    env: ChildEnv,
    #[serde(default)]
    via: Via,
    /// How many more times the child execs itself, each time with the same environment mode,
    /// before reporting.
    #[serde(default)]
    hops: u8,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ListenerQuery {
    #[serde(default)]
    env: ChildEnv,
    deadline_secs: Option<u64>,
}

/// The descriptor of the connection a request arrived on, see [`GatedListener`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct ConnectionFd(RawFd);

impl Connected<IncomingStream<'_, GatedListener>> for ConnectionFd {
    fn connect_info(stream: IncomingStream<'_, GatedListener>) -> Self {
        Self(stream.io().as_raw_fd())
    }
}

/// Server listener that stops accepting while a listener child serves, so that the child, rather
/// than this process, accepts the next connection.
pub(crate) struct GatedListener {
    listener: TcpListener,
    paused: watch::Receiver<bool>,
}

impl Listener for GatedListener {
    type Io = TcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            wait_until(&mut self.paused, false).await;
            tokio::select! {
                accepted = self.listener.accept() => match accepted {
                    Ok(accepted) => return accepted,
                    Err(error) => {
                        tracing::warn!(%error, "failed to accept a connection");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                },
                // Dropping the pending `accept` leaves the next connection to the child.
                () = wait_until(&mut self.paused, true) => {}
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.listener.local_addr()
    }
}

/// Waits until `paused` is `value`.
///
/// Doesn't hold the value's read guard once it returns, which would make
/// [`GatedListener::accept`] unusable by the server.
async fn wait_until(paused: &mut watch::Receiver<bool>, value: bool) {
    // The sender lives in `AppState` for as long as the server runs.
    let _ = paused.wait_for(|paused| *paused == value).await;
}

/// What the endpoints share with the server's listener.
#[derive(Clone)]
pub(crate) struct Inheritance {
    listener_fd: RawFd,
    pause: Arc<watch::Sender<bool>>,
    /// Held while a listener child runs, so only one runs at a time.
    listener_child: Arc<Mutex<()>>,
}

/// Wraps the server's listener so the endpoints can hand it to a child.
pub(crate) fn gated(listener: TcpListener) -> (GatedListener, Inheritance) {
    let (pause, paused) = watch::channel(false);
    let inheritance = Inheritance {
        listener_fd: listener.as_raw_fd(),
        pause: Arc::new(pause),
        listener_child: Arc::default(),
    };
    (GatedListener { listener, paused }, inheritance)
}

/// Runs the child side of an endpoint when the binary was started as one, returning its exit
/// code, or [`None`] when it should run the server.
pub(crate) fn run_child_command() -> Option<i32> {
    let arguments = std::env::args().skip(1).collect::<Vec<_>>();
    let (command, arguments) = arguments.split_first()?;
    let result = match command.as_str() {
        REPORT_SOCKET_COMMAND => report_socket_child(arguments),
        SERVE_LISTENER_COMMAND => serve_listener_child(arguments),
        _ => return None,
    };

    Some(match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("{command} failed: {error}");
            1
        }
    })
}

/// `GET /sockets`: the connection as this process observes it.
pub(crate) async fn sockets(ConnectInfo(fd): ConnectInfo<ConnectionFd>) -> Response {
    closing(report(fd.0).map(Json))
}

/// `GET /sockets/exec`: the connection as observed by a child exec-ed with a duplicate of it.
pub(crate) async fn sockets_exec(
    ConnectInfo(fd): ConnectInfo<ConnectionFd>,
    Query(query): Query<ExecQuery>,
) -> Response {
    closing(exec_report(fd.0, query).await.map(Json))
}

/// `GET /sockets/fork`: the connection as observed by a forked child.
pub(crate) async fn sockets_fork(ConnectInfo(fd): ConnectInfo<ConnectionFd>) -> Response {
    closing(fork_report(fd.0).await.map(Json))
}

/// `GET /listener/exec`: starts a child exec-ed with the server's listener, which accepts and
/// answers the next connection with a [`SocketReport`] and exits. This process stops accepting
/// until the child exits, at most `deadline_secs` later.
pub(crate) async fn listener_exec(
    State(state): State<AppState>,
    Query(query): Query<ListenerQuery>,
) -> Response {
    closing(
        start_listener_child(state.inheritance, query)
            .await
            .map(Json),
    )
}

/// Answers with `result`, and closes the connection once answered.
fn closing<T: IntoResponse>(result: io::Result<T>) -> Response {
    let response = match result {
        Ok(response) => response.into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response(),
    };
    ([(header::CONNECTION, "close")], response).into_response()
}

/// Observes `fd` through the libc calls remote-layer hooks.
fn report(fd: RawFd) -> io::Result<SocketReport> {
    // Borrowed: the descriptor belongs to the caller.
    let stream = ManuallyDrop::new(unsafe { StdTcpStream::from_raw_fd(fd) });
    Ok(SocketReport {
        pid: process::id(),
        local: stream.local_addr()?,
        peer: stream.peer_addr()?,
        remote_layer_loaded: remote_layer_loaded(),
    })
}

fn remote_layer_loaded() -> bool {
    fs::read_to_string("/proc/self/maps").is_ok_and(|maps| maps.contains("libmirrord_remote_layer"))
}

/// Duplicates `fd` without `FD_CLOEXEC`, so a child started meanwhile inherits it.
fn inheritable_dup(fd: RawFd) -> io::Result<OwnedFd> {
    let duplicate = unsafe { libc::dup(fd) };
    if duplicate == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(duplicate) })
}

fn child_command(env: ChildEnv, via: Via) -> io::Result<tokio::process::Command> {
    let mut command = tokio::process::Command::new(std::env::current_exe()?);
    if env == ChildEnv::Clear {
        command.env_clear();
    }
    if via == Via::Fork {
        // SAFETY: the callback does nothing.
        unsafe { command.pre_exec(|| Ok(())) };
    }
    Ok(command)
}

async fn exec_report(fd: RawFd, query: ExecQuery) -> io::Result<InheritedReport> {
    if query.hops > MAX_HOPS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("hops must be at most {MAX_HOPS}"),
        ));
    }

    let parent = report(fd)?;
    let inherited = inheritable_dup(fd)?;
    let child = child_command(query.env, query.via)?
        .args([
            REPORT_SOCKET_COMMAND,
            &inherited.as_raw_fd().to_string(),
            &query.hops.to_string(),
            query.env.as_str(),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn();
    drop(inherited);

    let output = child?.wait_with_output().await?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "socket report child failed with {}",
            output.status
        )));
    }
    let child = serde_json::from_slice(&output.stdout).map_err(io::Error::other)?;
    Ok(InheritedReport { parent, child })
}

/// Child side of [`sockets_exec`]: `<fd> <hops> <env>`.
fn report_socket_child(arguments: &[String]) -> io::Result<()> {
    let [fd, hops, env] = arguments else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected <fd> <hops> <env>",
        ));
    };
    let fd = fd.parse::<RawFd>().map_err(io::Error::other)?;
    let hops = hops.parse::<u8>().map_err(io::Error::other)?;
    let env = ChildEnv::parse(env)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "unknown env mode"))?;

    if hops > 0 {
        let mut command = process::Command::new(std::env::current_exe()?);
        command.args([
            REPORT_SOCKET_COMMAND,
            &fd.to_string(),
            &(hops - 1).to_string(),
            env.as_str(),
        ]);
        if env == ChildEnv::Clear {
            command.env_clear();
        }
        // Only returns on failure.
        return Err(command.exec());
    }

    let report = serde_json::to_string(&report(fd)?).map_err(io::Error::other)?;
    println!("{report}");
    Ok(())
}

async fn fork_report(fd: RawFd) -> io::Result<InheritedReport> {
    let parent = report(fd)?;

    let mut ends = [0; 2];
    if unsafe { libc::pipe(ends.as_mut_ptr()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    let [read_end, write_end] = ends.map(|end| unsafe { OwnedFd::from_raw_fd(end) });

    match unsafe { libc::fork() } {
        -1 => Err(io::Error::last_os_error()),
        0 => {
            // The child of a multithreaded process: it only reports and leaves, without running
            // destructors or touching the runtime.
            drop(read_end);
            let reported = report(fd)
                .and_then(|report| serde_json::to_vec(&report).map_err(io::Error::other))
                .and_then(|report| fs::File::from(write_end).write_all(&report));
            unsafe { libc::_exit(if reported.is_ok() { 0 } else { 1 }) }
        }
        pid => {
            drop(write_end);
            let (reported, status) = tokio::task::spawn_blocking(move || {
                let mut reported = Vec::new();
                let read = fs::File::from(read_end).read_to_end(&mut reported);
                let mut status = 0;
                unsafe { libc::waitpid(pid, &mut status, 0) };
                read.map(|_| (reported, status))
            })
            .await
            .map_err(io::Error::other)??;

            if !(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0) {
                return Err(io::Error::other(format!(
                    "forked child failed with status {status:#x}"
                )));
            }
            let child = serde_json::from_slice(&reported).map_err(io::Error::other)?;
            Ok(InheritedReport { parent, child })
        }
    }
}

async fn start_listener_child(
    inheritance: Inheritance,
    query: ListenerQuery,
) -> io::Result<ListenerChild> {
    let running = inheritance
        .listener_child
        .clone()
        .try_lock_owned()
        .map_err(|_| io::Error::new(io::ErrorKind::ResourceBusy, "a listener child is running"))?;
    let deadline = query
        .deadline_secs
        .unwrap_or(DEFAULT_LISTENER_DEADLINE_SECS);

    inheritance.pause.send_replace(true);
    let inherited = inheritable_dup(inheritance.listener_fd)?;
    let child = child_command(query.env, Via::Spawn)?
        .args([
            SERVE_LISTENER_COMMAND,
            &inherited.as_raw_fd().to_string(),
            &deadline.to_string(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn();
    drop(inherited);

    let mut child = match child {
        Ok(child) => child,
        Err(error) => {
            inheritance.pause.send_replace(false);
            return Err(error);
        }
    };
    let pid = child.id().unwrap_or_default();

    tokio::spawn(async move {
        match child.wait().await {
            Ok(status) => tracing::info!(pid, %status, "listener child exited"),
            Err(error) => tracing::warn!(pid, %error, "failed to wait for the listener child"),
        }
        inheritance.pause.send_replace(false);
        drop(running);
    });

    Ok(ListenerChild { pid })
}

/// Child side of [`listener_exec`]: `<fd> <deadline_secs>`. Accepts one connection on the
/// inherited listener and answers its request with a [`SocketReport`].
fn serve_listener_child(arguments: &[String]) -> io::Result<()> {
    let [fd, deadline_secs] = arguments else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected <fd> <deadline_secs>",
        ));
    };
    let fd = fd.parse::<RawFd>().map_err(io::Error::other)?;
    let deadline =
        Instant::now() + Duration::from_secs(deadline_secs.parse().map_err(io::Error::other)?);

    // The listener stays non-blocking: its file status flags are shared with the parent's runtime.
    let listener = unsafe { StdTcpListener::from_raw_fd(fd) };
    let mut stream = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "no connection arrived before the deadline",
            ));
        }

        let mut poll = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout = remaining.as_millis().try_into().unwrap_or(libc::c_int::MAX);
        if unsafe { libc::poll(&mut poll, 1, timeout) } == -1 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }

        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
            Err(error) => return Err(error),
        }
    };

    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    read_request_head(&mut stream)?;

    let body = serde_json::to_string(&report(stream.as_raw_fd())?).map_err(io::Error::other)?;
    write!(
        stream,
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
         connection: close\r\n\r\n{body}",
        body.len()
    )?;
    stream.flush()
}

/// Reads up to the end of the request's head. The endpoints this answers have no body.
fn read_request_head(stream: &mut StdTcpStream) -> io::Result<()> {
    let mut head = Vec::new();
    let mut buffer = [0; 1024];
    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
        if head.len() > 16 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "request head too large",
            ));
        }
        match stream.read(&mut buffer)? {
            0 => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed before the request head ended",
                ));
            }
            read => head.extend_from_slice(&buffer[..read]),
        }
    }
    Ok(())
}
