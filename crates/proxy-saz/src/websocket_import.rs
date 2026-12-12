//! Archive envelopes carry framed WebSocket observations, not HTTP entities.

use std::io::{BufRead, Read};

use transmog_core::{
    HeaderBlock,
    stream::{StreamHistory, StreamMessage},
};
use transmog_websocket::{
    CompressionError, ControlFrame, DataKind, DecodeError, Direction, FrameLimits, MessageDecoder,
    MessageEvent,
};

use crate::{ArchiveWebSocket, SazError};

const MAX_PAYLOAD: usize = 64 * 1024 * 1024;
const MAX_LINE: u64 = 1024;

pub(super) fn read(
    input: impl BufRead,
    member_size: u64,
    response: Option<&HeaderBlock>,
    budget: usize,
    canceled: impl Fn() -> bool,
) -> Result<ArchiveWebSocket, SazError> {
    if canceled() {
        return Err(SazError::Canceled);
    }
    // Keep one byte beyond the expected payload to force the ZIP EOF and CRC
    // check and distinguish a short member from an exact one.
    let mut input = input.take(
        member_size
            .checked_add(1)
            .ok_or(SazError::ImportLimitExceeded)?,
    );
    let extensions = response.and_then(|headers| headers.values("sec-websocket-extensions").next());
    let compression = extensions
        .and_then(|value| std::str::from_utf8(value).ok())
        .and_then(|value| {
            transmog_websocket::parse_extension_response(Some(value))
                .ok()
                .flatten()
        });
    let limit = if budget == usize::MAX {
        budget
    } else {
        budget.clamp(1, MAX_PAYLOAD)
    };
    let limits = FrameLimits {
        max_frame_payload_bytes: limit,
        max_message_payload_bytes: limit,
        max_buffered_bytes: limit.saturating_add(14),
    };
    let mut client = MessageDecoder::new(Direction::ClientToServer, limits, compression)
        .map_err(|_| SazError::InvalidArchive)?;
    let mut server = MessageDecoder::new(Direction::ServerToClient, limits, compression)
        .map_err(|_| SazError::InvalidArchive)?;
    let mut history = StreamHistory::default();
    let mut line = Vec::new();
    let mut frame = Vec::new();
    let local = budget == usize::MAX;
    while read_line(&mut input, &mut line, local)? {
        if canceled() {
            return Err(SazError::Canceled);
        }
        if line.is_empty() {
            continue;
        }
        let (direction, length) = field(&line).ok_or(SazError::InvalidArchive)?;
        let (sender, decoder) = match direction {
            "Request-Length" => ("client", &mut client),
            "Response-Length" => ("server", &mut server),
            _ => return Err(SazError::InvalidArchive),
        };
        let length = length
            .parse::<usize>()
            .map_err(|_| SazError::InvalidArchive)?;
        if length < 2 {
            return Err(SazError::InvalidArchive);
        }
        if length > limits.max_buffered_bytes {
            return Err(SazError::ImportLimitExceeded);
        }
        let millis = envelope_time(&mut input, &mut line, local)?;
        if length as u64 >= input.limit() {
            return Err(SazError::InvalidArchive);
        }
        read_frame(&mut input, &mut frame, length, &canceled)?;
        if !is_single_frame(&frame) {
            return Err(SazError::InvalidArchive);
        }
        for event in decoder.push_archived(&frame).map_err(|error| match error {
            DecodeError::BufferLimitExceeded
            | DecodeError::FrameLimitExceeded
            | DecodeError::MessageLimitExceeded
            | DecodeError::Compression(CompressionError::DecompressedLimitExceeded) => {
                SazError::ImportLimitExceeded
            }
            _ => SazError::InvalidArchive,
        })? {
            let mut message = archived_message(sender, event);
            message.at_millis = millis;
            if history
                .retained_bytes
                .saturating_add(message.retained_bytes())
                > budget
            {
                return Err(SazError::ImportLimitExceeded);
            }
            history.push(history.observed + 1, message);
        }
    }
    if input.limit() != 1 {
        return Err(SazError::InvalidArchive);
    }
    Ok(ArchiveWebSocket {
        history,
        unfinished_messages: u64::from(client.has_pending_input())
            + u64::from(server.has_pending_input()),
    })
}

fn read_frame(
    input: &mut impl Read,
    frame: &mut Vec<u8>,
    length: usize,
    canceled: &impl Fn() -> bool,
) -> Result<(), SazError> {
    // Neither the ZIP size nor the frame envelope proves the bytes exist.
    // Grow by one read at a time so a truncated member cannot reserve the
    // entire declared length before the first read.
    frame.clear();
    while frame.len() < length {
        if canceled() {
            return Err(SazError::Canceled);
        }
        let start = frame.len();
        frame.resize(start + (length - start).min(16 * 1024), 0);
        input.read_exact(&mut frame[start..])?;
    }
    Ok(())
}

fn is_single_frame(frame: &[u8]) -> bool {
    let mask_bytes = if frame[1] & 0x80 == 0 { 0 } else { 4 };
    let (header_bytes, payload_bytes) = match frame[1] & 0x7f {
        126 => (
            4,
            frame
                .get(2..4)
                .map(|bytes| u64::from(u16::from_be_bytes(bytes.try_into().expect("two bytes")))),
        ),
        127 => (
            10,
            frame
                .get(2..10)
                .map(|bytes| u64::from_be_bytes(bytes.try_into().expect("eight bytes"))),
        ),
        short => (2, Some(u64::from(short))),
    };
    frame
        .len()
        .checked_sub(header_bytes + mask_bytes)
        .is_some_and(|length| {
            payload_bytes.and_then(|bytes| usize::try_from(bytes).ok()) == Some(length)
        })
}

fn read_line(input: &mut impl BufRead, line: &mut Vec<u8>, local: bool) -> Result<bool, SazError> {
    line.clear();
    // The outer reader already confines desktop input to this ZIP member.
    let limit = if local { u64::MAX } else { MAX_LINE };
    if input
        .take(limit.saturating_add(1))
        .read_until(b'\n', line)?
        == 0
    {
        return Ok(false);
    }
    if line.len() as u64 > limit || line.pop() != Some(b'\n') {
        return Err(SazError::InvalidArchive);
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    Ok(true)
}

fn field(line: &[u8]) -> Option<(&str, &str)> {
    let (name, value) = std::str::from_utf8(line).ok()?.split_once(':')?;
    Some((name, value.trim_ascii()))
}

fn envelope_time(
    input: &mut impl BufRead,
    line: &mut Vec<u8>,
    local: bool,
) -> Result<u64, SazError> {
    let mut millis = 0;
    for _ in 0..if local { usize::MAX } else { 32 } {
        if !read_line(input, line, local)? {
            return Err(SazError::InvalidArchive);
        }
        if line.is_empty() {
            return Ok(millis);
        }
        let (name, value) = field(line).ok_or(SazError::InvalidArchive)?;
        if name == "DoneRead"
            && let Ok(time) =
                time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
        {
            millis = u64::try_from(time.unix_timestamp_nanos() / 1_000_000).unwrap_or(0);
        }
    }
    Err(SazError::InvalidArchive)
}

fn archived_message(sender: &str, event: MessageEvent) -> StreamMessage {
    match event {
        MessageEvent::Message(message) => {
            let kind = match message.kind {
                DataKind::Text => "text",
                DataKind::Binary => "binary",
            };
            let mut result = StreamMessage::new(sender, kind, message.payload);
            result.compressed = message.was_compressed;
            result
        }
        MessageEvent::Control(ControlFrame::Ping(bytes)) => {
            StreamMessage::new(sender, "ping", bytes)
        }
        MessageEvent::Control(ControlFrame::Pong(bytes)) => {
            StreamMessage::new(sender, "pong", bytes)
        }
        MessageEvent::Control(ControlFrame::Close(frame)) => {
            let mut result = StreamMessage::new(sender, "close", frame.reason.into());
            result.close_code = frame.code;
            result
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn read_fixture(
        member: &[u8],
        response: Option<&HeaderBlock>,
        budget: usize,
    ) -> Result<ArchiveWebSocket, SazError> {
        read(member, member.len() as u64, response, budget, || false)
    }

    fn envelope(frames: &[u8]) -> Vec<u8> {
        let mut member = Vec::new();
        write!(
            member,
            "\r\nResponse-Length: {}\r\nID: 1\r\n\r\n",
            frames.len()
        )
        .unwrap();
        member.extend_from_slice(frames);
        member.extend_from_slice(b"\r\n");
        member
    }

    #[test]
    fn missing_payload_fails_before_allocating_the_declared_frame() {
        let length = (isize::MAX as u64) + 1;
        let input = format!("Response-Length: {length}\r\n\r\n");
        assert!(matches!(
            read(input.as_bytes(), length + 128, None, usize::MAX, || false),
            Err(SazError::Io(error)) if error.kind() == std::io::ErrorKind::UnexpectedEof
        ));
    }

    #[test]
    fn long_optional_envelope_fields_fit_the_desktop_member() {
        let mut member = b"\r\nResponse-Length: 3\r\n".to_vec();
        for _ in 0..40 {
            write!(member, "Optional: {}\r\n", "x".repeat(1025)).unwrap();
        }
        member.extend_from_slice(b"\r\n\x81\x01a\r\n");
        assert!(read_fixture(&member, None, 4096).is_err());
        assert!(read_fixture(&member, None, usize::MAX).is_ok());
    }

    #[test]
    fn restores_compressed_message_using_recorded_extension() {
        use transmog_websocket::{Frame, PerMessageDeflate, PerMessageDeflateCodec, encode_frame};

        let text = b"synthetic compressed frame";
        let payload =
            PerMessageDeflateCodec::new(PerMessageDeflate::default(), Direction::ServerToClient)
                .unwrap()
                .compress(text)
                .unwrap();
        let wire = encode_frame(
            &Frame {
                fin: true,
                compressed: true,
                opcode: 1,
                payload: payload.into(),
            },
            Direction::ServerToClient,
            None,
        )
        .unwrap();
        let headers = HeaderBlock::from_fields(vec![
            transmog_core::HeaderField::try_new(
                "Sec-WebSocket-Extensions",
                "permessage-deflate; server_max_window_bits=9",
            )
            .unwrap(),
        ]);
        let member = envelope(&wire);
        let history = read_fixture(&member, Some(&headers), 4096).unwrap().history;
        assert_eq!(history.items[0].message.payload.as_ref(), text);
        assert!(history.items[0].message.compressed);
    }

    #[test]
    fn requires_one_complete_wire_frame_per_envelope_and_bounds_retention() {
        for wire in [b"\x89\x00\x8a\x00".as_slice(), b"\x81\x02a".as_slice()] {
            assert!(matches!(
                read_fixture(&envelope(wire), None, 4096),
                Err(SazError::InvalidArchive)
            ));
        }
        assert!(matches!(
            read_fixture(&envelope(b"\x81\x01a"), None, 128),
            Err(SazError::ImportLimitExceeded)
        ));
    }

    #[test]
    fn keeps_complete_messages_when_a_fragment_is_unfinished_or_abandoned() {
        let mut member = envelope(b"\x81\x01a");
        member.extend(envelope(b"\x01\x01b"));
        let archived = read_fixture(&member, None, 4096).unwrap();
        assert_eq!(archived.unfinished_messages, 1);
        assert_eq!(archived.history.items.len(), 1);
        assert_eq!(archived.history.items[0].message.payload.as_ref(), b"a");

        member.extend(envelope(b"\x88\x00"));
        let archived = read_fixture(&member, None, 4096).unwrap();
        assert_eq!(archived.unfinished_messages, 0);
        assert_eq!(archived.history.items.len(), 2);
        assert_eq!(archived.history.items[1].message.kind, "close");

        member.extend(envelope(b"\x8a\x01c"));
        let archived = read_fixture(&member, None, 4096).unwrap();
        assert_eq!(archived.history.items[2].message.kind, "pong");
    }

    #[test]
    fn requires_exact_member_size() {
        let member = envelope(b"\x81\x01a");
        for size in [member.len() - 3, member.len() + 1] {
            assert!(matches!(
                read(member.as_slice(), size as u64, None, 4096, || false),
                Err(SazError::InvalidArchive)
            ));
        }
    }
}
