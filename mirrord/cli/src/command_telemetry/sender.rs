//! The sender: the `mirrord report-command` process that sends the reports of one queue file.

use std::{
    fs::{self, File, Metadata},
    io::{self, Read, Seek, Write},
    os::{
        fd::{AsFd, RawFd},
        unix::fs::MetadataExt,
    },
    process, thread,
    time::{Duration, Instant},
};

use futures::{StreamExt, stream};
use itertools::Itertools;
use mirrord_analytics::{ReportClient, ReportTarget};
use nix::unistd::{alarm, close, setsid};

use super::{QUEUE_FILE, QUEUE_SIZE_LIMIT, QueueLine, QueuedReport, seconds_since_epoch};
use crate::{data, util::reparent_to_init};

/// How long a sender leaves its queue file in place for more commands to append to it.
const BATCH_INTERVAL: Duration = Duration::from_secs(1);

/// The longest time that a sender runs. The reports that it didn't send by then are lost.
///
/// Nothing waits for a sender, so without the limit nothing would end one whose connection
/// stalls, or one that waits for a name lookup that doesn't answer.
const SENDER_TIME_LIMIT: Duration = Duration::from_secs(6);

/// A sender drops a report that is older than this.
///
/// An event gets the time at which the server receives it, so a report that waited for long
/// would count for the wrong time. A report waits when its queue file got no sender, for example
/// because the command was killed before it started one. The next command that reports then
/// starts a sender for that file.
const REPORT_MAX_AGE: Duration = Duration::from_secs(60);

/// How many reports a sender sends at the same time.
const REPORTS_SENT_AT_ONCE: usize = 16;

/// A sender takes no report from a queue file that is larger than this, in bytes, so that a file
/// that isn't a queue doesn't fill its memory. Commands stop appending at [`QUEUE_SIZE_LIMIT`],
/// and the rest is room for the lines that senders append.
const QUEUE_READ_LIMIT: u64 = 2 * QUEUE_SIZE_LIMIT;

/// Runs the sender: sends the reports of the queue file that is the standard input, and ends the
/// process.
///
/// `main` must call this before anything else, for two reasons. The sender closes the files that
/// it inherited, which must not include a file that the process opened itself. And nothing that
/// can wait, such as the lock of the user data, may run before the sender has set its time limit.
/// The limit is an alarm until the fork, which the forked process doesn't inherit, and a thread
/// after it.
///
/// The sender cuts itself off from the command that started it, so that nothing that waits for
/// the command waits for the sender:
/// - It closes the files that it inherited, as [`close_inherited_files`] describes.
/// - It forks, and the process that the command started ends at once. So the sender gets the
///   process that adopts orphans as its parent, which is process 1 unless a process took that
///   role, and the command or the program that `mirrord exec` turns into doesn't stay its parent.
///   A container is the exception, because its process 1 is the program that the container
///   started with. When that program is `mirrord`, the sender ends with the command, or becomes a
///   child of the program that `mirrord exec` turns into.
/// - It gets its own session, so that it doesn't get the signals of the terminal of the command.
pub(crate) fn run() -> ! {
    let started = Instant::now();
    let _ = alarm::set(SENDER_TIME_LIMIT.as_secs().try_into().unwrap_or(u32::MAX));

    // SAFETY: `reparent_to_init` forks, which is safe in a process that has started no thread
    // yet. `main` has done nothing before this.
    if close_inherited_files().is_ok()
        && let Some(queue) = inherited_queue()
        && unsafe { reparent_to_init() }.is_ok()
    {
        thread::spawn(move || {
            thread::sleep(SENDER_TIME_LIMIT.saturating_sub(started.elapsed()));
            process::exit(0);
        });
        let _ = setsid();

        let _ = rustls::crypto::CryptoProvider::install_default(
            rustls::crypto::aws_lc_rs::default_provider(),
        );
        // The lock succeeds for the one that the command took, because that lock belongs to the
        // open file. Where a lock belongs to a process instead, as on NFS on Linux, the lock of
        // the command ended with its descriptor, and the sender takes its own after the fork,
        // which such a lock doesn't pass through. It fails when another sender locked the file,
        // which then sends its reports.
        if queue.try_lock().is_ok()
            && let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            && let Ok(client) = ReportClient::new()
        {
            runtime.block_on(send_reports(queue, &client));
            // Before the runtime is dropped, which would wait for a name lookup that doesn't
            // answer.
            process::exit(0);
        }
    }

    process::exit(0)
}

/// Closes the files that the sender inherited from the command, except the standard streams.
///
/// Otherwise the sender would keep them open after the command has ended, and a program that
/// waits for one of them to close, such as the reader of a pipe, would wait for the sender.
///
/// Fails when the files can't be listed, as in a root directory without `/dev/fd`.
fn close_inherited_files() -> io::Result<()> {
    let inherited = fs::read_dir("/dev/fd")?
        .filter_map(|file| file.ok()?.file_name().to_str()?.parse::<RawFd>().ok())
        .filter(|fd| *fd > 2)
        .collect_vec();

    for fd in inherited {
        let _ = close(fd);
    }

    Ok(())
}

/// The queue file that the command that started this sender locked and handed over as the
/// standard input.
///
/// `None` for a standard input that isn't a queue file, as when a person runs the sender.
fn inherited_queue() -> Option<File> {
    // A second descriptor of the same open file, so the lock stays with the standard input.
    let queue = File::from(io::stdin().as_fd().try_clone_to_owned().ok()?);
    let file = queue.metadata().ok()?;

    // A queue file whose sender removed its name has no link.
    let is_queue = file.is_file() && (file.nlink() == 0 || has_queue_name(&file));
    is_queue.then_some(queue)
}

/// Whether `file` is the file that has the name of the queue file.
fn has_queue_name(file: &Metadata) -> bool {
    fs::symlink_metadata(data::default_path(QUEUE_FILE))
        .is_ok_and(|named| (named.dev(), named.ino()) == (file.dev(), file.ino()))
}

/// Sends the reports of `queue` until it has none left.
async fn send_reports(mut queue: File, client: &ReportClient) {
    tokio::time::sleep(BATCH_INTERVAL).await;

    // A command that reports from here on begins a new queue file, gets its lock and starts a
    // sender of its own.
    if queue.metadata().is_ok_and(|file| has_queue_name(&file)) {
        let _ = fs::remove_file(data::default_path(QUEUE_FILE));
    }

    loop {
        // A command that opened the file before it lost its name can still append to it, so the
        // sender takes reports until it finds none. It ends when it can't take them, as on a
        // full disk, because the reports would then be found again, by this sender and the next.
        loop {
            let Ok(reports) = take_reports(&mut queue) else {
                return;
            };
            if reports.is_empty() {
                break;
            }

            stream::iter(reports)
                .for_each_concurrent(REPORTS_SENT_AT_ONCE, |report| {
                    let sent = client.send_serialized(ReportTarget::CliCommand, report);
                    async move {
                        let _ = sent.await;
                    }
                })
                .await;
        }

        // A command that appended while the file was locked relies on this sender, so the sender
        // reads once more after it gives up the lock. A command that appends from here on gets
        // the lock, and starts the next sender of the file.
        let _ = queue.unlock();
        let has_reports = unsent_reports(&mut queue).is_ok_and(|(reports, _)| !reports.is_empty());
        // Another sender has the lock when a command started one in the meantime.
        if !has_reports || queue.try_lock().is_err() {
            return;
        }
    }
}

/// Takes the reports of `queue` that no sender took yet: appends a [`QueueLine::Checkpoint`] for
/// them, and returns those that aren't older than [`REPORT_MAX_AGE`]. Takes no report when the
/// file can't be read or written.
///
/// Must be called with the lock of `queue`.
fn take_reports(queue: &mut File) -> io::Result<Vec<String>> {
    let (reports, sent_until) = unsent_reports(queue)?;
    if reports.is_empty() {
        return Ok(Vec::new());
    }

    // Starts with a line end, so that a line before it that a full disk cut short doesn't make
    // the checkpoint unreadable.
    let checkpoint = serde_json::to_string(&QueueLine::Checkpoint { sent_until })?;
    queue.write_all(format!("\n{checkpoint}\n").as_bytes())?;

    let now = seconds_since_epoch();
    let reports = reports
        .into_iter()
        .filter(|queued| now.saturating_sub(queued.queued_at) <= REPORT_MAX_AGE.as_secs())
        .map(|queued| queued.report)
        .collect();

    Ok(reports)
}

/// Reads the reports of `queue` that no sender took yet. Also returns the position in the file
/// at which the lines that it read end, in bytes.
fn unsent_reports(queue: &mut File) -> io::Result<(Vec<QueuedReport>, usize)> {
    // A sender that read only a part of the file wouldn't find the checkpoints after that part,
    // and would take the reports before them again.
    if queue.metadata()?.len() > QUEUE_READ_LIMIT {
        return Err(io::ErrorKind::FileTooLarge.into());
    }

    let mut content = Vec::new();
    queue.rewind()?;
    // The file can grow after the check above.
    Read::take(&mut *queue, QUEUE_READ_LIMIT).read_to_end(&mut content)?;

    let mut position = 0;
    let mut sent_until = 0;
    let mut reports = Vec::new();
    let lines = content
        .split_inclusive(|byte| *byte == b'\n')
        // The last line has no end while its command still writes it.
        .filter(|line| line.ends_with(b"\n"));
    for line in lines {
        match serde_json::from_slice(line) {
            Ok(QueueLine::Report(report)) => reports.push((position, report)),
            Ok(QueueLine::Checkpoint { sent_until: until }) => sent_until = sent_until.max(until),
            // Such as an empty line, or one that a full disk cut short.
            Err(_) => {}
        }
        position += line.len();
    }

    let unsent = reports
        .into_iter()
        .filter(|(start, _)| *start >= sent_until)
        .map(|(_, report)| report)
        .collect();

    Ok((unsent, position))
}
