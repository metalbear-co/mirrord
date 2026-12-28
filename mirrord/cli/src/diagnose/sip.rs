use std::{
    borrow::Cow,
    io::{self, IsTerminal, Write},
    time::{Duration, Instant},
};

use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    terminal,
};
use mirrord_analytics::{
    AnalyticValue, AnalyticsReporter, ReportTarget, Reporter, SanitizedString,
};
use mirrord_progress::{Progress, ProgressTracker};
use mirrord_sip::rosetta::{
    RosettaFallbackEntry, acquire_rosetta_fallback_report_lock, load_rosetta_fallbacks,
    mark_rosetta_fallbacks_reported, try_acquire_rosetta_fallback_report_lock,
};
use nix::sys::signal::{self, Signal};
use uuid::Uuid;

use crate::CliResult;

async fn send_entries(
    entries: &[RosettaFallbackEntry],
    mut analytics: AnalyticsReporter,
) -> CliResult<usize> {
    let report_entries: Vec<AnalyticValue> = entries
        .iter()
        .filter_map(|entry| {
            let entry = RosettaFallbackEntry {
                binary_path: sanitize_binary_path(&entry.binary_path).into_owned(),
                os_version: entry.os_version.clone(),
            };
            serde_json::to_string(&entry)
                .ok()
                .map(|value| SanitizedString::new_plaintext(&value).into())
        })
        .collect();
    analytics.get_mut().add("binaries", report_entries);

    analytics.send_now(true).await?;
    mark_rosetta_fallbacks_reported(entries)?;
    Ok(entries.len())
}

fn sanitize_binary_path(binary_path: &str) -> Cow<'_, str> {
    let Some((prefix, remainder)) = binary_path.split_once("/Users/") else {
        return Cow::Borrowed(binary_path);
    };
    let suffix = remainder
        .find('/')
        .map_or("", |index| remainder.get(index..).unwrap_or_default());
    Cow::Owned(format!("{prefix}/Users/<redacted>{suffix}"))
}

pub(crate) async fn send_sip_report(watch: drain::Watch, machine_id: Uuid) -> CliResult<()> {
    let _report_lock = acquire_rosetta_fallback_report_lock()?;
    let entries = load_rosetta_fallbacks()?;
    if entries.is_empty() {
        println!("There are no unreported Rosetta fallback entries.");
        return Ok(());
    }

    let sent = send_entries(
        &entries,
        AnalyticsReporter::for_event(ReportTarget::MissingX86Binaries, true, watch, machine_id),
    )
    .await?;
    println!("Sent {sent} Rosetta fallback entries.");
    Ok(())
}

/// How long the report prompt waits for an answer before it continues without sending.
const PROMPT_TIMEOUT: Duration = Duration::from_secs(15);

/// The user's answer to the report prompt.
enum PromptAnswer {
    Send,
    /// `n`, Enter, Esc, or the timeout.
    Skip,
    /// Ctrl+C, which raw mode delivers as a key press instead of SIGINT.
    Interrupt,
}

/// Leaves raw mode on drop, so the terminal works again on every return path. A terminal left in
/// raw mode breaks the user's shell after `execve`.
struct RawModeGuard;

impl RawModeGuard {
    fn enable() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
    }
}

/// Asks whether to send the report, with a countdown of [`PROMPT_TIMEOUT`].
///
/// Reads single key presses in raw mode. A line read from stdin can't be cancelled when the
/// countdown ends, and would keep consuming the user's input until `execve`. Raw mode also stops
/// the terminal from echoing input into the countdown line.
fn ask_to_send() -> io::Result<PromptAnswer> {
    let deadline = Instant::now() + PROMPT_TIMEOUT;
    let _raw_mode = RawModeGuard::enable()?;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(PromptAnswer::Skip);
        }
        eprint!(
            "\rSend the Rosetta fallback report now? [y/N] (continuing in {}s) ",
            remaining.as_millis().div_ceil(1000)
        );
        io::stderr().flush()?;

        if !event::poll(remaining.min(Duration::from_secs(1)))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        match key.code {
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                return Ok(PromptAnswer::Interrupt);
            }
            // Only a plain `y` is consent to send the report, not a shortcut such as Ctrl+Y.
            KeyCode::Char('y' | 'Y')
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                return Ok(PromptAnswer::Send);
            }
            KeyCode::Char('n' | 'N') | KeyCode::Enter | KeyCode::Esc => {
                return Ok(PromptAnswer::Skip);
            }
            _ => {}
        }
    }
}

/// Asks the user to send the recorded Rosetta fallbacks, before `mirrord exec` starts the user
/// application.
///
/// Asks on every run while unreported entries exist. A skipped prompt doesn't block the run: it
/// continues after [`PROMPT_TIMEOUT`].
pub async fn prompt_sip_report(
    progress: &ProgressTracker,
    watch: drain::Watch,
    machine_id: Uuid,
) -> CliResult<()> {
    match load_rosetta_fallbacks() {
        Ok(entries) if entries.is_empty() => return Ok(()),
        Ok(_) => {}
        Err(error) => {
            progress.warning(&format!(
                "Failed to read the Rosetta fallback report: {error}"
            ));
            return Ok(());
        }
    };

    progress.warning(
        "mirrord recorded protected macOS binaries that required Rosetta. Run `mirrord diagnose sip-report` to send the report later.",
    );
    // The prompt reads stdin and writes to stderr. Without a terminal on both, no one can see or
    // answer it.
    if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        return Ok(());
    }

    let _report_lock = match try_acquire_rosetta_fallback_report_lock() {
        Ok(Some(lock)) => lock,
        Ok(None) => return Ok(()),
        Err(error) => {
            progress.warning(&format!(
                "Failed to lock the Rosetta fallback report: {error}"
            ));
            return Ok(());
        }
    };
    let entries = match load_rosetta_fallbacks() {
        Ok(entries) if entries.is_empty() => return Ok(()),
        Ok(entries) => entries,
        Err(error) => {
            progress.warning(&format!(
                "Failed to read the Rosetta fallback report: {error}"
            ));
            return Ok(());
        }
    };

    let answer = progress.suspend(|| -> io::Result<PromptAnswer> {
        eprintln!("The report contains:");
        for entry in &entries {
            eprintln!(
                "  {} (macOS {})",
                sanitize_binary_path(&entry.binary_path),
                entry.os_version,
            );
        }
        let answer = ask_to_send();
        eprintln!();
        answer
    });

    // report errors _after_ progress.suspend(), otherwise we get a deadlock
    match answer {
        Ok(PromptAnswer::Send) => {
            let sent = send_entries(
                &entries,
                AnalyticsReporter::for_event(
                    ReportTarget::MissingX86Binaries,
                    true,
                    watch,
                    machine_id,
                ),
            )
            .await?;
            progress.info(&format!("Sent {sent} Rosetta fallback entries."));
        }
        Ok(PromptAnswer::Skip) => {}
        Ok(PromptAnswer::Interrupt) => {
            // Stop as on Ctrl+C at any other point. The exit is for a handler that catches SIGINT.
            let _ = signal::raise(Signal::SIGINT);
            std::process::exit(130);
        }
        Err(error) => progress.warning(&format!("Failed to use the report prompt: {error}")),
    }

    Ok(())
}
