//! A worker: a process of the worker binary that evaluates filters for the service, one request
//! at a time, over the socket it is started with.
//!
//! All limits are enforced by the kernel on the worker process, so a filter cannot opt out of
//! them, and the way the worker dies tells the service which limit it was:
//!
//! | limit    | mechanism                                         | worker ends with |
//! |----------|---------------------------------------------------|------------------|
//! | CPU time | CPU-time timer armed around each filter           | `SIGXCPU`        |
//! | memory   | `RLIMIT_DATA`; the failed allocation aborts       | `SIGABRT`        |
//! | stack    | `RLIMIT_STACK`; the guard page faults             | `SIGSEGV`        |
//!
//! The wall-clock limit is the service's: it stops waiting and kills the worker.

use std::{
    fs::{self, File},
    io::{self, BufReader, Write},
    os::{
        fd::{FromRawFd, OwnedFd, RawFd},
        unix::net::UnixStream,
    },
    panic,
    time::Duration,
};

use caps::CapSet;
use nix::sys::{
    prctl,
    resource::{Resource, setrlimit},
    signal::{SigEvent, SigHandler, SigevNotify, Signal, signal},
    time::TimeSpec,
    timer::{Expiration, Timer, TimerSetTimeFlags},
};
use nix::time::ClockId;
use nix::unistd::{close, dup2_stderr, dup2_stdout};

use super::{
    Config, jq,
    wire::{self, Request, verdict},
};

/// Signal of the CPU-time timer.
pub const CPU_TIME_SIGNAL: Signal = Signal::SIGXCPU;
/// Signal a worker dies with when an allocation fails: the Rust runtime aborts.
pub const MEMORY_SIGNAL: Signal = Signal::SIGABRT;
/// Signal a worker dies with when it runs off its stack.
pub const STACK_SIGNAL: Signal = Signal::SIGSEGV;

/// Exit code of a worker that could not apply its limits and therefore refused to serve.
const EXIT_SETUP_FAILED: i32 = 70;
/// Exit code of a worker in which jaq panicked.
const EXIT_PANICKED: i32 = 71;
/// Exit code of a worker that got a request it could not read.
const EXIT_BAD_REQUEST: i32 = 72;

/// The worker binary's whole life. Returns its exit code.
///
/// The service starts the binary with one end of a Unix stream socket as its standard input, and
/// sends the worker's [`Config`] over it before the first request.
pub fn main() -> i32 {
    match prepare() {
        Ok(Prepared {
            socket,
            config,
            data_limit,
        }) => run(socket, &config, data_limit),
        Err(_) => EXIT_SETUP_FAILED,
    }
}

/// A worker ready for its limits, as [`prepare`] leaves it.
struct Prepared {
    /// The worker's end of its socket, its standard input.
    socket: UnixStream,
    config: Config,
    /// The `RLIMIT_DATA` to apply: the configured budget plus what the worker already holds.
    data_limit: u64,
}

/// Takes the socket off standard input, reads the config, and readies the worker for its limits.
fn prepare() -> io::Result<Prepared> {
    close_inherited()?;
    // Safety: standard input is the socket, and nothing else in the worker uses it.
    let socket = UnixStream::from(unsafe { OwnedFd::from_raw_fd(libc::STDIN_FILENO) });
    let config = wire::read_config(&mut &socket)?;
    drop_privileges()?;
    // Parsed before the worker measures itself, so that jaq's library is not charged to the
    // memory a filter may use.
    jq::init();
    let data_limit = data_size()? + config.memory.get();
    Ok(Prepared {
        socket,
        config,
        data_limit,
    })
}

/// Closes every descriptor but the standard streams.
///
/// `exec` closes only the descriptors marked close-on-exec. Rust marks every descriptor it
/// creates, but a C library in the service, such as librdkafka, may not, and the worker would
/// hold its sockets and files open for as long as it lives.
fn close_inherited() -> io::Result<()> {
    // Listed in full first: the listing has a descriptor of its own, which closing during the
    // iteration would pull out from under it. Collecting into a Vec is necessary.
    let inherited = fs::read_dir("/proc/self/fd")?
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<RawFd>().ok())
        .collect::<Vec<_>>();
    for fd in inherited {
        if fd > libc::STDERR_FILENO {
            // The list includes the listing's descriptor, which is closed already.
            let _ = close(fd);
        }
    }
    Ok(())
}

/// Drops every privilege the service may have run with. A worker needs none.
fn drop_privileges() -> io::Result<()> {
    prctl::set_no_new_privs()?;
    for set in [
        CapSet::Ambient,
        CapSet::Inheritable,
        CapSet::Effective,
        CapSet::Permitted,
    ] {
        caps::clear(None, set).map_err(io::Error::other)?;
    }
    Ok(())
}

/// Size in bytes of the mappings that `RLIMIT_DATA` is charged against.
fn data_size() -> io::Result<u64> {
    fs::read_to_string("/proc/self/status")?
        .lines()
        .find_map(|line| line.strip_prefix("VmData:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|kilobytes| kilobytes.parse::<u64>().ok())
        .map(|kilobytes| kilobytes * 1024)
        .ok_or_else(|| io::Error::other("couldn't parse `VmData:` in /proc/self/status"))
}

/// Applies the limits to a ready worker and serves requests. Returns its exit code.
///
/// `data_limit` is its `RLIMIT_DATA`: the configured budget plus what the worker already holds.
pub fn run(socket: UnixStream, config: &Config, data_limit: u64) -> i32 {
    let Ok(timer) = set_up(config, data_limit) else {
        return EXIT_SETUP_FAILED;
    };
    match serve(socket, timer, config) {
        Ok(()) => 0,
        Err(_) => EXIT_BAD_REQUEST,
    }
}

fn set_up(config: &Config, data_limit: u64) -> io::Result<Timer> {
    // A worker holds nothing of the service's: not its environment, which jq's `env` would
    // otherwise expose to the filter, and not its output streams.
    //
    // Safety: the worker has a single thread, so nothing reads the environment concurrently.
    unsafe { nix::env::clearenv() }.map_err(io::Error::other)?;
    let null = File::options().write(true).open("/dev/null")?;
    dup2_stdout(&null)?;
    dup2_stderr(&null)?;
    drop(null);

    setrlimit(Resource::RLIMIT_DATA, data_limit, data_limit)?;
    // The worker runs on the stack of the trampoline's only thread, which the kernel grows on
    // demand up to this limit. Stack is not charged to `RLIMIT_DATA`, so without its own limit
    // (it can be "unlimited" in a container) runaway recursion would be bounded by nothing.
    setrlimit(
        Resource::RLIMIT_STACK,
        config.stack.get(),
        config.stack.get(),
    )?;
    // Nothing below opens a file, creates one, starts a process or should leave a core dump.
    setrlimit(Resource::RLIMIT_NOFILE, 0, 0)?;
    setrlimit(Resource::RLIMIT_FSIZE, 0, 0)?;
    setrlimit(Resource::RLIMIT_NPROC, 0, 0)?;
    setrlimit(Resource::RLIMIT_CORE, 0, 0)?;
    // `RLIMIT_CORE` does not stop a core dump piped to a handler such as apport or
    // systemd-coredump, which can hold a dying worker for a second or more. A process that is
    // not dumpable is never dumped. It cannot be traced by its user either.
    prctl::set_dumpable(false)?;

    // The Rust runtime catches the guard-page fault of a stack overflow to print a message, and
    // then aborts. With the default action restored the worker dies of `SIGSEGV` itself, which
    // keeps running off the stack distinguishable from running out of memory.
    //
    // Safety: restoring the default action installs no handler.
    unsafe { signal(STACK_SIGNAL, SigHandler::SigDfl) }?;

    // jaq does not panic on valid use. If it does anyway, die with a code of its own instead of
    // unwinding or aborting, so the death is not mistaken for a limit.
    panic::set_hook(Box::new(|_| {
        // Safety: `_exit` only terminates the calling process.
        unsafe { libc::_exit(EXIT_PANICKED) }
    }));

    // Counts CPU time of this process only, and the worker has one thread: the time measured is
    // the time spent on the evaluation.
    Ok(Timer::new(
        ClockId::CLOCK_PROCESS_CPUTIME_ID,
        SigEvent::new(SigevNotify::SigevSignal {
            signal: CPU_TIME_SIGNAL,
            si_value: 0,
        }),
    )?)
}

fn serve(stream: UnixStream, mut timer: Timer, config: &Config) -> io::Result<()> {
    let mut reader = BufReader::new(&stream);
    let mut writer = &stream;
    let cpu_time = config.cpu_time;

    // Ends when the service closes its end of the socket.
    while let Some(request) = wire::read_request(&mut reader, config)? {
        match request {
            Request::Check(source) => match limited(&mut timer, cpu_time, || jq::compile(&source))?
            {
                Ok(_) => writer.write_all(&[wire::VALID])?,
                Err(message) => writer.write_all(&wire::encode_invalid(&message))?,
            },
            Request::Evaluate { input, filters } => {
                let parsed = limited(&mut timer, cpu_time, || {
                    jaq_json::read::parse_single(&input)
                })?;
                drop(input);
                let Ok(input) = parsed else {
                    writer.write_all(&[wire::INPUT_INVALID])?;
                    continue;
                };
                writer.write_all(&[wire::INPUT_OK])?;

                for source in filters {
                    // Each filter gets the whole budget, compiling it included.
                    let result = limited(&mut timer, cpu_time, || match jq::compile(&source) {
                        Ok(filter) if jq::matches(&filter, input.clone()) => verdict::TRUE,
                        Ok(_) => verdict::FALSE,
                        Err(_) => verdict::INVALID_FILTER,
                    })?;
                    // Unbuffered: the verdict must reach the socket before the next filter gets
                    // the chance to kill the worker.
                    writer.write_all(&[result])?;
                }
            }
        }
    }
    Ok(())
}

/// Runs `f` with the CPU-time timer armed for `cpu_time`.
fn limited<T>(timer: &mut Timer, cpu_time: Duration, f: impl FnOnce() -> T) -> io::Result<T> {
    let armed = Expiration::OneShot(TimeSpec::from_duration(cpu_time));
    // A zero expiration disarms the timer.
    let disarmed = Expiration::OneShot(TimeSpec::new(0, 0));
    timer.set(armed, TimerSetTimeFlags::empty())?;
    let result = f();
    timer.set(disarmed, TimerSetTimeFlags::empty())?;
    Ok(result)
}
