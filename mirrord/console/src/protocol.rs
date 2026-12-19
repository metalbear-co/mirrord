//! Messages between a logging process and mirrord-console.
//!
//! The process sends one [`Hello`], then a [`ContextRecord`] per log line. The console sends
//! nothing back, except [`ContextAccepted`] in answer to [`Record::context_offer`]. Each message
//! is framed by `mirrord_intproxy_protocol::codec`.

use std::{env, process, time::SystemTime};

use bincode::{
    Decode, Encode,
    de::{Decoder, read::Reader},
    enc::Encoder,
    error::{DecodeError, EncodeError},
};
use log::Level;

#[derive(Debug, Encode, Decode)]
pub struct ProcessInfo {
    pub args: Vec<String>,
    pub env: Vec<String>,
    pub cwd: Option<String>,
    pub id: u64,
}

const MIRRORD_CI_API_KEY: &str = "MIRRORD_CI_API_KEY";

#[derive(Debug, Encode, Decode)]
pub struct Hello {
    pub process_info: ProcessInfo,
}

impl Hello {
    /// Creates a new [`Hello`] message from the environment of the current process.
    pub fn from_env() -> Self {
        Self {
            process_info: ProcessInfo {
                args: env::args().collect(),
                env: env::vars()
                    .filter(|(name, _)| name != MIRRORD_CI_API_KEY)
                    .map(|(name, value)| format!("{name}={value}"))
                    .collect(),
                cwd: env::current_dir()
                    .map(|p| p.to_str().map(String::from))
                    .unwrap_or(None),
                id: process::id().into(),
            },
        }
    }
}

/// Variants of this enum match those of [`Level`].
/// Created because [`Level`] does not implement [`Encode`]/[`Decode`].
#[derive(Debug, Encode, Decode)]
pub enum EncodableLevel {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl From<Level> for EncodableLevel {
    fn from(value: Level) -> Self {
        match value {
            Level::Debug => Self::Debug,
            Level::Error => Self::Error,
            Level::Info => Self::Info,
            Level::Trace => Self::Trace,
            Level::Warn => Self::Warn,
        }
    }
}

impl From<EncodableLevel> for Level {
    fn from(value: EncodableLevel) -> Self {
        match value {
            EncodableLevel::Debug => Self::Debug,
            EncodableLevel::Error => Self::Error,
            EncodableLevel::Info => Self::Info,
            EncodableLevel::Trace => Self::Trace,
            EncodableLevel::Warn => Self::Warn,
        }
    }
}

#[derive(Debug, Encode, Decode)]
pub struct Metadata {
    pub level: EncodableLevel,
    pub target: String,
}

#[derive(Debug, Encode, Decode)]
pub struct Record {
    pub metadata: Metadata,
    pub message: String,
    pub module_path: Option<String>,
    pub file: Option<String>,
    pub line: Option<u32>,
}

impl<'a> From<&'a log::Record<'_>> for Record {
    fn from(record: &'a log::Record) -> Self {
        Self {
            metadata: Metadata {
                level: record.level().into(),
                target: record.target().to_owned(),
            },
            message: record.args().to_string(),
            module_path: record.module_path().map(|s| s.to_owned()),
            file: record.file().map(|s| s.to_owned()),
            line: record.line(),
        }
    }
}

impl Record {
    /// The record that offers [`RecordContext`] to the console.
    ///
    /// A console that reads the context answers with [`ContextAccepted`]. An older console logs
    /// this as an ordinary line and never answers, so the logger goes on with plain records.
    pub fn context_offer() -> Self {
        Self {
            metadata: Metadata {
                level: EncodableLevel::Debug,
                target: CONTEXT_OFFER_TARGET.to_owned(),
            },
            message: format!(
                "offering each record's original time and pid (version {CONTEXT_VERSION}); \
                 without an answer, records are sent without them"
            ),
            module_path: None,
            file: None,
            line: None,
        }
    }
}

/// Target of [`Record::context_offer`].
pub const CONTEXT_OFFER_TARGET: &str = "mirrord_console::context_offer";

/// The version of [`RecordContext`] this crate sends and reads.
///
/// The console answers the offer with the version it reads. A logger sends the context only when
/// that version is at least its own.
pub const CONTEXT_VERSION: u32 = 1;

/// The console's answer to [`Record::context_offer`]: it reads the [`RecordContext`] after each
/// record.
#[derive(Debug, Encode, Decode)]
pub struct ContextAccepted {
    pub version: u32,
}

/// When and where a record was logged.
///
/// A logger keeps the records logged before its console is reachable, and sends them once it is.
/// The console's own clock then says when a record arrived, not when it was logged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Encode, Decode)]
pub struct RecordContext {
    /// When the record was logged.
    pub time: SystemTime,
    /// The process that logged it.
    pub pid: u32,
}

impl RecordContext {
    /// The context of a record this process logs right now.
    pub fn now() -> Self {
        Self {
            time: SystemTime::now(),
            pid: process::id(),
        }
    }
}

/// A [`Record`], with its [`RecordContext`] when the console accepted one.
///
/// On the wire it is the [`Record`], then the context when there is one. Without a context it is
/// byte for byte a [`Record`], which keeps both directions compatible:
///
/// - An older console decodes it as a [`Record`]. It rejects the bytes of a context as left over,
///   which is why a logger sends one only after [`ContextAccepted`].
/// - This console decodes a [`Record`] from an older logger as a record without context.
#[derive(Debug)]
pub struct ContextRecord {
    pub record: Record,
    pub context: Option<RecordContext>,
}

impl Encode for ContextRecord {
    fn encode<E: Encoder>(&self, encoder: &mut E) -> Result<(), EncodeError> {
        self.record.encode(encoder)?;
        match &self.context {
            Some(context) => context.encode(encoder),
            None => Ok(()),
        }
    }
}

impl<Context> Decode<Context> for ContextRecord {
    /// Bytes left in the frame after the record are its context.
    ///
    /// The codec decodes each frame from a slice, whose reader can tell. A reader that cannot
    /// (`peek_read` gives `None`) decodes the record as one without context.
    fn decode<D: Decoder<Context = Context>>(decoder: &mut D) -> Result<Self, DecodeError> {
        let record = Record::decode(decoder)?;
        let context = match decoder.reader().peek_read(1) {
            Some(_) => Some(RecordContext::decode(decoder)?),
            None => None,
        };

        Ok(Self { record, context })
    }
}

bincode::impl_borrow_decode!(ContextRecord);

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use mirrord_intproxy_protocol::codec::{CodecError, SyncDecoder, SyncEncoder};

    use super::*;

    /// 2026-12-10T12:00:00.123456Z, a time with microseconds to lose.
    const LOGGED_AT: Duration = Duration::from_micros(1_796_904_000_123_456);

    const PID: u32 = 4242;

    fn record(message: &str) -> Record {
        Record {
            metadata: Metadata {
                level: EncodableLevel::Info,
                target: "mirrord_console::tests".to_owned(),
            },
            message: message.to_owned(),
            module_path: Some("mirrord_console::tests".to_owned()),
            file: Some("protocol.rs".to_owned()),
            line: Some(7),
        }
    }

    fn context() -> RecordContext {
        RecordContext {
            time: SystemTime::UNIX_EPOCH + LOGGED_AT,
            pid: PID,
        }
    }

    /// One message, framed the way a logger sends it.
    fn frame<T: Encode>(message: &T) -> Vec<u8> {
        let mut encoder = SyncEncoder::new(Vec::new());
        encoder.send(message).expect("a message encodes");
        encoder.into_inner()
    }

    /// An older console reads a record sent without context, so a logger that got no answer to
    /// its offer still reaches it.
    #[test]
    fn an_old_console_reads_a_record_sent_without_context() {
        let sent = ContextRecord {
            record: record("plain"),
            context: None,
        };

        let received = SyncDecoder::<Record, _>::new(frame(&sent).as_slice())
            .receive()
            .expect("an older console decodes a record without context")
            .expect("one frame was sent");

        assert_eq!(received.message, "plain");
        assert_eq!(received.line, Some(7));
    }

    /// An older console fails on a record sent with context, so a logger must wait for
    /// [`ContextAccepted`] before it sends one.
    #[test]
    fn an_old_console_rejects_a_record_sent_with_context() {
        let sent = ContextRecord {
            record: record("with context"),
            context: Some(context()),
        };

        let received = SyncDecoder::<Record, _>::new(frame(&sent).as_slice()).receive();

        assert!(
            matches!(received, Err(CodecError::DecodeError(_))),
            "an older console must see the context as left-over bytes, got {received:?}"
        );
    }

    /// This console reads a record from an older logger, one that never sends a context.
    #[test]
    fn a_new_console_reads_a_record_from_an_old_logger() {
        let received = SyncDecoder::<ContextRecord, _>::new(frame(&record("old")).as_slice())
            .receive()
            .expect("a plain record decodes")
            .expect("one frame was sent");

        assert_eq!(received.record.message, "old");
        assert_eq!(received.context, None, "an older logger sends no context");
    }

    /// This console reads when and where a record was logged, to the microsecond.
    #[test]
    fn a_new_console_reads_the_context() {
        let sent = ContextRecord {
            record: record("timed"),
            context: Some(context()),
        };

        let received = SyncDecoder::<ContextRecord, _>::new(frame(&sent).as_slice())
            .receive()
            .expect("a record with context decodes")
            .expect("one frame was sent");

        assert_eq!(received.record.message, "timed");
        assert_eq!(received.context, Some(context()));
    }
}
