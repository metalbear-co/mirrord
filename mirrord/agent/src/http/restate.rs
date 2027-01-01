//! Restate invocations, which carry the headers of the client that started them in their body.
//!
//! restate-server runs a handler by sending `POST /invoke/{service}/{handler}` to the worker.
//! The request's own headers are Restate's (`x-restate-invocation-id` and the like). The headers
//! of the client that called Restate, such as `baggage`, travel in the body: a stream of
//! messages, each an 8-byte header (`u16` type, `u16` flags, `u32` length, big endian) and a
//! protobuf message. The stream starts with a `StartMessage` and then the journal, whose first
//! entry, the `InputCommandMessage`, holds those headers. Every attempt of an invocation, a retry
//! or a resume after a suspension, is a new request that starts the same way.
//!
//! The header filters match on these headers too (see [`super::filter::HttpFilter`]), so the
//! agent reads the body up to the end of that first entry before it decides where an invocation
//! goes. The rest of the body is still on its way then: in bidirectional mode it stays open while
//! the handler runs.
//!
//! The protocol is described in `service-invocation-protocol.md` of
//! <https://github.com/restatedev/service-protocol>, and the messages in
//! `dev/restate/service/protocol.proto` of the same repository.

use std::{
    error::Error,
    io::{self, Read},
};

use http::{Method, header::CONTENT_TYPE, request::Parts};
use mirrord_nightly_polyfill::error::Report;

/// Start of the `content-type` of every invocation request, followed by the protocol version,
/// like `application/vnd.restate.invocation.v6`.
const INVOCATION_CONTENT_TYPE_PREFIX: &str = "application/vnd.restate.invocation.";

/// Length of the header in front of each message of an invocation's body.
const MESSAGE_HEADER_LEN: usize = 8;

/// Type of the `StartMessage`, the first message of an invocation's body.
const START_MESSAGE_TYPE: u16 = 0x0000;

/// Type of the `InputCommandMessage`, the first entry of the journal, which follows the
/// `StartMessage`. Older protocol versions call it `InputEntryMessage`, with the same type and
/// the same field for the headers.
const INPUT_COMMAND_TYPE: u16 = 0x0400;

/// Field number of `repeated Header headers` in the `InputCommandMessage`.
const INPUT_HEADERS_FIELD: u64 = 1;

/// Field numbers of `string key` and `string value` in a `Header`.
const HEADER_KEY_FIELD: u64 = 1;
const HEADER_VALUE_FIELD: u64 = 2;

/// Whether the request is restate-server running a handler, judged by its method and
/// `content-type`.
pub fn is_invocation(parts: &Parts) -> bool {
    parts.method == Method::POST
        && parts
            .headers
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with(INVOCATION_CONTENT_TYPE_PREFIX))
}

/// The client headers of a Restate invocation, read from `body_head`, the buffered start of its
/// body. [`None`] for a request that is not an invocation, and when the first `max_len` bytes of
/// `body_head` hold no complete, readable `InputCommandMessage`.
pub fn invocation_headers(
    parts: &Parts,
    body_head: impl Read,
    max_len: u64,
) -> Option<Vec<String>> {
    if !is_invocation(parts) {
        return None;
    }
    match InvocationPrefix::read(body_head.take(max_len)) {
        InvocationPrefix::Headers(headers) => Some(headers),
        InvocationPrefix::Incomplete | InvocationPrefix::Malformed => None,
    }
}

/// How many bytes of an invocation's body hold its client headers, as far as `body`, the
/// buffered start of the body, tells. Each message header gives its message's length, so the
/// answer grows as the two headers arrive: the first header's end, then the second header's end,
/// then the end of the `InputCommandMessage`. A message of the wrong type ends the count at its
/// header, since that much shows the body is malformed. Reads past the first message without
/// keeping it.
pub fn prefix_len(mut body: impl Read) -> u64 {
    let mut needed = 0;
    for expected in [START_MESSAGE_TYPE, INPUT_COMMAND_TYPE] {
        needed += MESSAGE_HEADER_LEN as u64;
        let mut header = [0; MESSAGE_HEADER_LEN];
        if body.read_exact(&mut header).is_err() {
            break;
        }
        let (message_type, len) = parse_header(header);
        if message_type != expected {
            break;
        }
        needed += len;
        if io::copy(&mut (&mut body).take(len), &mut io::sink()).is_err() {
            break;
        }
    }
    needed
}

/// Logs that buffering the start of an invocation, which holds its client headers, failed.
pub fn warn_client_headers_unread(error: &impl Error) {
    tracing::warn!(
        error = %Report::new(error),
        "failed to buffer the start of a Restate invocation, which holds its client headers"
    );
}

/// What the start of an invocation's body says about the client's headers.
#[derive(Debug, PartialEq, Eq)]
enum InvocationPrefix {
    /// The body read so far ends before the end of the `InputCommandMessage`.
    Incomplete,
    /// The `InputCommandMessage` is complete, with these headers, formatted `name: value` like
    /// the request's own headers for the header filters.
    Headers(Vec<String>),
    /// The body doesn't start like an invocation, or its `InputCommandMessage` can't be read, so
    /// it has no client headers to give.
    Malformed,
}

impl InvocationPrefix {
    /// Reads the start of an invocation's body. A reader that ends early gives
    /// [`InvocationPrefix::Incomplete`].
    fn read(mut body: impl Read) -> Self {
        match read_message(&mut body, START_MESSAGE_TYPE) {
            Message::Incomplete => return Self::Incomplete,
            Message::Unexpected => return Self::Malformed,
            Message::Read(_) => {}
        }
        match read_message(&mut body, INPUT_COMMAND_TYPE) {
            Message::Incomplete => Self::Incomplete,
            Message::Unexpected => Self::Malformed,
            Message::Read(message) => {
                input_headers(&message).map_or(Self::Malformed, Self::Headers)
            }
        }
    }
}

/// One message of an invocation's body, as `read_message` finds it.
enum Message {
    /// The reader ends before the message does.
    Incomplete,
    /// The message has another type than the one expected there, or the reader fails.
    Unexpected,
    /// The message's bytes, without its header.
    Read(Vec<u8>),
}

/// Reads one message with its header, which must give the `expected` type.
fn read_message(body: &mut impl Read, expected: u16) -> Message {
    let mut header = [0; MESSAGE_HEADER_LEN];
    match body.read_exact(&mut header) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Message::Incomplete,
        Err(_) => return Message::Unexpected,
    }
    let (message_type, len) = parse_header(header);
    if message_type != expected {
        return Message::Unexpected;
    }

    // `take` stops where the body ends, so a length the body doesn't back reads only what the
    // body has.
    let mut message = Vec::new();
    if body.take(len).read_to_end(&mut message).is_err() {
        return Message::Unexpected;
    }
    if (message.len() as u64) < len {
        return Message::Incomplete;
    }
    Message::Read(message)
}

/// The type and the length of the message that a message header starts.
fn parse_header(header: [u8; MESSAGE_HEADER_LEN]) -> (u16, u64) {
    let [type_high, type_low, _, _, len @ ..] = header;
    (
        u16::from_be_bytes([type_high, type_low]),
        u64::from(u32::from_be_bytes(len)),
    )
}

/// The `headers` of an `InputCommandMessage`, [`None`] when this reader can't parse the message
/// or a header is not UTF-8.
fn input_headers(mut message: &[u8]) -> Option<Vec<String>> {
    let mut headers = Vec::new();
    while !message.is_empty() {
        let (field, value) = next_field(&mut message)?;
        if let (INPUT_HEADERS_FIELD, FieldValue::Bytes(header)) = (field, value) {
            headers.push(header_line(header)?);
        }
    }
    Some(headers)
}

/// A `Header` formatted `name: value` with the name in lowercase, the way the header filters see
/// the request's own headers.
fn header_line(mut header: &[u8]) -> Option<String> {
    let mut name = "";
    let mut value = "";
    while !header.is_empty() {
        match next_field(&mut header)? {
            (HEADER_KEY_FIELD, FieldValue::Bytes(bytes)) => name = str::from_utf8(bytes).ok()?,
            (HEADER_VALUE_FIELD, FieldValue::Bytes(bytes)) => value = str::from_utf8(bytes).ok()?,
            _ => {}
        }
    }
    Some(format!("{}: {value}", name.to_ascii_lowercase()))
}

/// The value of a protobuf field. Only length-delimited values are kept, since the fields read
/// here are all strings or messages.
enum FieldValue<'a> {
    Bytes(&'a [u8]),
    Other,
}

/// Takes the next field off `message`: its number and value. [`None`] when the bytes end within
/// the field, or for a group or an invalid wire type.
fn next_field<'a>(message: &mut &'a [u8]) -> Option<(u64, FieldValue<'a>)> {
    let key = next_varint(message)?;
    let field = key >> 3;
    let value = match key & 0b111 {
        // varint
        0 => {
            next_varint(message)?;
            FieldValue::Other
        }
        // 64-bit
        1 => {
            *message = message.get(8..)?;
            FieldValue::Other
        }
        // length-delimited
        2 => {
            let len = usize::try_from(next_varint(message)?).ok()?;
            let (bytes, rest) = message.split_at_checked(len)?;
            *message = rest;
            FieldValue::Bytes(bytes)
        }
        // 32-bit
        5 => {
            *message = message.get(4..)?;
            FieldValue::Other
        }
        // groups, which Restate's messages don't use, and invalid wire types
        _ => return None,
    };
    Some((field, value))
}

/// Takes a varint off `bytes`, [`None`] when it doesn't end within 10 bytes, the most a `u64`
/// needs.
fn next_varint(bytes: &mut &[u8]) -> Option<u64> {
    let mut value = 0_u64;
    for (index, byte) in bytes.iter().take(10).enumerate() {
        value |= u64::from(byte & 0x7f) << (7 * index);
        if byte & 0x80 == 0 {
            *bytes = bytes.get(index + 1..)?;
            return Some(value);
        }
    }
    None
}

#[cfg(test)]
mod test {
    use http::Request;

    use super::*;

    /// A protobuf varint.
    fn varint(mut value: u64) -> Vec<u8> {
        let mut out = Vec::new();
        while value >= 0x80 {
            out.push((value as u8) | 0x80);
            value >>= 7;
        }
        out.push(value as u8);
        out
    }

    /// A length-delimited protobuf field.
    fn field(number: u64, bytes: &[u8]) -> Vec<u8> {
        [
            varint(number << 3 | 2),
            varint(bytes.len() as u64),
            bytes.to_vec(),
        ]
        .concat()
    }

    /// A message with its 8-byte header.
    fn message(message_type: u16, body: &[u8]) -> Vec<u8> {
        let len = u32::try_from(body.len()).expect("test messages are small");
        [
            message_type.to_be_bytes().as_slice(),
            &[0, 0],
            &len.to_be_bytes(),
            body,
        ]
        .concat()
    }

    /// The start of an invocation's body: a `StartMessage` with an id, then an
    /// `InputCommandMessage` with `headers` and an input value, in the order restate-server 1.8.1
    /// sends them. The input value is raw bytes, since the decoder skips that field.
    fn prefix(headers: &[(&str, &str)]) -> Vec<u8> {
        let mut input: Vec<u8> = headers
            .iter()
            .flat_map(|(key, value)| {
                let header = [
                    field(HEADER_KEY_FIELD, key.as_bytes()),
                    field(HEADER_VALUE_FIELD, value.as_bytes()),
                ]
                .concat();
                field(INPUT_HEADERS_FIELD, &header)
            })
            .collect();
        input.extend(field(14, br#""input""#));
        [
            message(START_MESSAGE_TYPE, &field(1, b"invocation-id")),
            message(INPUT_COMMAND_TYPE, &input),
        ]
        .concat()
    }

    fn invocation_parts() -> Parts {
        Request::post("/invoke/Greeter/greet")
            .header(CONTENT_TYPE, format!("{INVOCATION_CONTENT_TYPE_PREFIX}v6"))
            .body(())
            .expect("the request is valid")
            .into_parts()
            .0
    }

    const NO_LIMIT: u64 = u64::MAX;

    #[test]
    fn whole_start_gives_the_client_headers() {
        let body = prefix(&[("Baggage", "mirrord-session=alice"), ("x-other", "1")]);

        assert_eq!(
            invocation_headers(&invocation_parts(), body.as_slice(), NO_LIMIT),
            Some(vec![
                "baggage: mirrord-session=alice".to_owned(),
                "x-other: 1".to_owned()
            ])
        );
        assert_eq!(prefix_len(body.as_slice()), body.len() as u64);
    }

    #[test]
    fn every_shorter_cut_asks_for_more() {
        let body = prefix(&[("baggage", "mirrord-session=alice")]);

        for cut in 0..body.len() {
            let head = body.get(..cut).expect("cut is shorter than the body");
            assert_eq!(
                invocation_headers(&invocation_parts(), head, NO_LIMIT),
                None,
                "cut at {cut}"
            );
            assert!(prefix_len(head) > cut as u64, "cut at {cut}");
        }
    }

    #[test]
    fn rest_of_an_open_body_is_left_alone() {
        let start = prefix(&[("baggage", "mirrord-session=bob")]);
        // A bidirectional body goes on with more messages after the start.
        let body = [start.as_slice(), &message(0x0C00, b"more"), &[0, 0]].concat();

        assert_eq!(
            invocation_headers(&invocation_parts(), body.as_slice(), NO_LIMIT),
            Some(vec!["baggage: mirrord-session=bob".to_owned()])
        );
        assert_eq!(prefix_len(body.as_slice()), start.len() as u64);
    }

    #[test]
    fn wrong_message_type_is_malformed_at_its_header() {
        let start = message(0x0001, &[0; 32]);
        let body = [start.as_slice(), &prefix(&[("baggage", "x")])].concat();

        assert_eq!(
            InvocationPrefix::read(body.as_slice()),
            InvocationPrefix::Malformed
        );
        assert_eq!(prefix_len(body.as_slice()), MESSAGE_HEADER_LEN as u64);

        let first = message(START_MESSAGE_TYPE, &[]);
        let wrong_second = [first.as_slice(), &message(0x0001, &[0; 4])].concat();
        assert_eq!(
            InvocationPrefix::read(wrong_second.as_slice()),
            InvocationPrefix::Malformed
        );
        assert_eq!(
            prefix_len(wrong_second.as_slice()),
            2 * MESSAGE_HEADER_LEN as u64
        );
    }

    #[test]
    fn unreadable_headers_are_malformed() {
        // A header value that is not UTF-8.
        let header = [
            field(HEADER_KEY_FIELD, b"baggage"),
            field(HEADER_VALUE_FIELD, &[0xFF]),
        ]
        .concat();
        let body = [
            message(START_MESSAGE_TYPE, &[]),
            message(INPUT_COMMAND_TYPE, &field(INPUT_HEADERS_FIELD, &header)),
        ]
        .concat();

        assert_eq!(
            InvocationPrefix::read(body.as_slice()),
            InvocationPrefix::Malformed
        );
    }

    #[test]
    fn start_over_the_limit_gives_no_headers() {
        let body = prefix(&[("baggage", "mirrord-session=alice")]);
        let len = body.len() as u64;

        assert_eq!(
            invocation_headers(&invocation_parts(), body.as_slice(), len - 1),
            None
        );
        assert!(invocation_headers(&invocation_parts(), body.as_slice(), len).is_some());
    }

    #[test]
    fn other_requests_are_not_invocations() {
        let body = prefix(&[("baggage", "mirrord-session=alice")]);
        let json = Request::post("/invoke/Greeter/greet")
            .header(CONTENT_TYPE, "application/json")
            .body(())
            .expect("the request is valid")
            .into_parts()
            .0;
        let get = Request::get("/invoke/Greeter/greet")
            .header(CONTENT_TYPE, format!("{INVOCATION_CONTENT_TYPE_PREFIX}v6"))
            .body(())
            .expect("the request is valid")
            .into_parts()
            .0;

        assert_eq!(invocation_headers(&json, body.as_slice(), NO_LIMIT), None);
        assert_eq!(invocation_headers(&get, body.as_slice(), NO_LIMIT), None);
    }
}
