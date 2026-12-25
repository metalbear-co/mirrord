//! The `mirrord report-command` process, which sends one queue file.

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

const BATCH_INTERVAL: Duration = Duration::from_secs(1);

const SENDER_TIME_LIMIT: Duration = Duration::from_secs(6);

const REPORT_MAX_AGE: Duration = Duration::from_secs(60);

const REPORTS_SENT_AT_ONCE: usize = 16;

const QUEUE_READ_LIMIT: u64 = 2 * QUEUE_SIZE_LIMIT;

/// Must run first in `main`: it closes inherited file descriptors and forks.
pub(crate) fn run() -> ! {
    let started = Instant::now();
    let _ = alarm::set(SENDER_TIME_LIMIT.as_secs().try_into().unwrap_or(u32::MAX));

    // SAFETY: forking is safe because `main` has started no thread yet.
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
        // An NFS lock doesn't survive the fork, so it is taken again.
        if queue.try_lock().is_ok()
            && let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            && let Ok(client) = ReportClient::new()
        {
            // Exiting inside this block skips a runtime drop that can hang on DNS.
            runtime.block_on(send_reports(queue, &client));
            process::exit(0);
        }
    }

    process::exit(0)
}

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

fn inherited_queue() -> Option<File> {
    let queue = File::from(io::stdin().as_fd().try_clone_to_owned().ok()?);
    let file = queue.metadata().ok()?;

    let is_queue = file.is_file() && (file.nlink() == 0 || has_queue_name(&file));
    is_queue.then_some(queue)
}

fn has_queue_name(file: &Metadata) -> bool {
    fs::symlink_metadata(data::default_path(QUEUE_FILE))
        .is_ok_and(|named| (named.dev(), named.ino()) == (file.dev(), file.ino()))
}

async fn send_reports(mut queue: File, client: &ReportClient) {
    tokio::time::sleep(BATCH_INTERVAL).await;

    if queue.metadata().is_ok_and(|file| has_queue_name(&file)) {
        let _ = fs::remove_file(data::default_path(QUEUE_FILE));
    }

    loop {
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

        let _ = queue.unlock();
        let has_reports = unsent_reports(&mut queue).is_ok_and(|(reports, _)| !reports.is_empty());
        if !has_reports || queue.try_lock().is_err() {
            return;
        }
    }
}

fn take_reports(queue: &mut File) -> io::Result<Vec<String>> {
    let (reports, sent_until) = unsent_reports(queue)?;
    if reports.is_empty() {
        return Ok(Vec::new());
    }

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

fn unsent_reports(queue: &mut File) -> io::Result<(Vec<QueuedReport>, usize)> {
    // A partial read would miss checkpoints and send reports twice.
    if queue.metadata()?.len() > QUEUE_READ_LIMIT {
        return Err(io::ErrorKind::FileTooLarge.into());
    }

    let mut content = Vec::new();
    queue.rewind()?;
    Read::take(&mut *queue, QUEUE_READ_LIMIT).read_to_end(&mut content)?;

    let mut position = 0;
    let mut sent_until = 0;
    let mut reports = Vec::new();
    let lines = content
        .split_inclusive(|byte| *byte == b'\n')
        .filter(|line| line.ends_with(b"\n"));
    for line in lines {
        match serde_json::from_slice(line) {
            Ok(QueueLine::Report(report)) => reports.push((position, report)),
            Ok(QueueLine::Checkpoint { sent_until: until }) => sent_until = sent_until.max(until),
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
