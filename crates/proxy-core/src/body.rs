use std::{
    borrow::Cow,
    num::NonZeroUsize,
    task::{Context, Poll},
};

use bytes::{Bytes, BytesMut};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::mpsc;

use crate::HeaderBlock;

/// A protocol-neutral HTTP body frame.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum BodyFrame {
    /// Body bytes. Empty frames remain representable.
    Data(Bytes),
    /// Terminal trailer block.
    Trailers(HeaderBlock),
}

impl BodyFrame {
    /// Returns the number of data bytes in a complete collection of frames.
    pub fn total_data_length(frames: &[Self]) -> u64 {
        frames.iter().fold(0, |length, frame| match frame {
            Self::Data(bytes) => length.saturating_add(bytes.len() as u64),
            Self::Trailers(_) => length,
        })
    }
}

/// One bounded, protocol-neutral body stream.
///
/// The channel releases transport flow-control credit only as its receiver is
/// polled, so an idle consumer cannot accumulate more than the configured
/// number of frames between adapters.
pub struct BodyStream {
    receiver: mpsc::Receiver<Result<BodyFrame, BodyStreamError>>,
    ended_at_headers: bool,
}

impl std::fmt::Debug for BodyStream {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BodyStream")
            .field("remaining_capacity", &self.receiver.capacity())
            .finish_non_exhaustive()
    }
}

impl BodyStream {
    /// Whether all producers have finished and no frames or errors remain.
    /// A temporarily empty live stream is not complete.
    pub fn is_end_stream(&self) -> bool {
        self.receiver.is_closed() && self.receiver.is_empty()
    }

    /// Whether the transport already knew the body was empty when it handed off the head.
    pub const fn ended_at_headers(&self) -> bool {
        self.ended_at_headers
    }

    /// Carries proof that the transport had already reached the end of the body at the head.
    #[must_use]
    pub const fn with_end_at_headers(mut self) -> Self {
        self.ended_at_headers = true;
        self
    }

    /// Creates one bounded body channel with an explicit nonzero frame limit.
    pub fn channel(capacity: NonZeroUsize) -> (BodyStreamSender, Self) {
        let (sender, receiver) = mpsc::channel(capacity.get());
        (
            BodyStreamSender { sender },
            Self {
                receiver,
                ended_at_headers: false,
            },
        )
    }

    /// Waits for the next body frame or terminal stream error.
    pub async fn recv(&mut self) -> Option<Result<BodyFrame, BodyStreamError>> {
        self.receiver.recv().await
    }

    /// Polls the next body frame for use by protocol-specific `Body` adapters.
    pub fn poll_recv(
        &mut self,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<BodyFrame, BodyStreamError>>> {
        self.receiver.poll_recv(context)
    }

    /// Attempts to receive a frame without waiting.
    ///
    /// # Errors
    ///
    /// Returns Tokio's bounded-channel state when no frame is ready or all
    /// senders have closed.
    pub fn try_recv(
        &mut self,
    ) -> Result<Result<BodyFrame, BodyStreamError>, mpsc::error::TryRecvError> {
        self.receiver.try_recv()
    }
}

/// Sending half of a bounded protocol-neutral body stream.
#[derive(Clone, Debug)]
pub struct BodyStreamSender {
    sender: mpsc::Sender<Result<BodyFrame, BodyStreamError>>,
}

impl BodyStreamSender {
    /// Sends one frame while applying bounded-channel backpressure.
    ///
    /// # Errors
    ///
    /// Returns [`BodyChannelClosed`] when the receiving transport was
    /// cancelled or otherwise dropped.
    pub async fn send(
        &self,
        frame: Result<BodyFrame, BodyStreamError>,
    ) -> Result<(), BodyChannelClosed> {
        self.sender.send(frame).await.map_err(|_| BodyChannelClosed)
    }

    /// Sends one frame from a dedicated blocking producer while retaining the
    /// same finite channel backpressure.
    ///
    /// # Errors
    /// Returns [`BodyChannelClosed`] when the receiving transport was dropped.
    pub fn blocking_send(
        &self,
        frame: Result<BodyFrame, BodyStreamError>,
    ) -> Result<(), BodyChannelClosed> {
        self.sender
            .blocking_send(frame)
            .map_err(|_| BodyChannelClosed)
    }

    /// Attempts to send without waiting for channel capacity.
    ///
    /// # Errors
    ///
    /// Returns Tokio's bounded-channel error with the original item when the
    /// channel is full or its receiver has closed.
    pub fn try_send(
        &self,
        frame: Result<BodyFrame, BodyStreamError>,
    ) -> Result<(), mpsc::error::TrySendError<Result<BodyFrame, BodyStreamError>>> {
        self.sender.try_send(frame)
    }

    /// Whether the receiving transport has been dropped.
    pub fn is_closed(&self) -> bool {
        self.sender.is_closed()
    }

    /// Waits for the receiving transport or application consumer to be dropped.
    pub async fn closed(&self) {
        self.sender.closed().await;
    }
}

/// A body stream receiver was cancelled before accepting a frame.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[error("body stream receiver closed")]
pub struct BodyChannelClosed;

/// Error carried in-band on a protocol-neutral body stream.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum BodyStreamError {
    /// A configured byte limit would be exceeded.
    #[error("body stream limit {limit} exceeded by attempted size {attempted}")]
    LimitExceeded {
        /// Configured maximum.
        limit: usize,
        /// Size after accepting the attempted frame.
        attempted: usize,
    },
    /// Data appeared after a terminal trailers frame.
    #[error("body stream data appeared after trailers")]
    DataAfterTrailers,
    /// More than one terminal trailers block appeared.
    #[error("body stream contained duplicate trailers")]
    DuplicateTrailers,
    /// No body frame arrived before the configured idle deadline.
    #[error("body stream exceeded its idle timeout")]
    IdleTimeout,
    /// A callback or protocol adapter terminated the stream.
    #[error("body stream failed: {0}")]
    Failed(String),
}

/// Explicitly bounded helper for modifiers that need a complete body.
#[derive(Debug)]
pub struct BoundedBodyBuffer {
    limit: usize,
    data: BytesMut,
    trailers: Option<HeaderBlock>,
}

impl BoundedBodyBuffer {
    /// Creates a buffer with an exact byte limit.
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            data: BytesMut::new(),
            trailers: None,
        }
    }

    /// Appends one frame, rejecting duplicate trailers and data after trailers.
    ///
    /// # Errors
    ///
    /// Returns [`BodyLimitError`] when the byte limit would be exceeded or the
    /// frame ordering is invalid.
    pub fn push(&mut self, frame: BodyFrame) -> Result<(), BodyLimitError> {
        match frame {
            BodyFrame::Data(bytes) => {
                if self.trailers.is_some() {
                    return Err(BodyLimitError::DataAfterTrailers);
                }
                let attempted = self.data.len().checked_add(bytes.len()).ok_or(
                    BodyLimitError::LimitExceeded {
                        limit: self.limit,
                        attempted: usize::MAX,
                    },
                )?;
                if attempted > self.limit {
                    return Err(BodyLimitError::LimitExceeded {
                        limit: self.limit,
                        attempted,
                    });
                }
                self.data.extend_from_slice(&bytes);
            }
            BodyFrame::Trailers(trailers) => {
                if self.trailers.replace(trailers).is_some() {
                    return Err(BodyLimitError::DuplicateTrailers);
                }
            }
        }
        Ok(())
    }

    /// Maximum accepted data size.
    #[must_use]
    pub const fn limit(&self) -> usize {
        self.limit
    }

    /// Current buffered data size.
    pub fn len(&self) -> usize {
        self.data.len()
    }

    /// Whether no body bytes have been buffered.
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// Consumes the buffer into data and optional trailers.
    pub fn finish(self) -> (Bytes, Option<HeaderBlock>) {
        (self.data.freeze(), self.trailers)
    }

    /// Releases buffered bytes followed by any terminal trailers.
    #[must_use]
    pub fn into_frames(self) -> Vec<BodyFrame> {
        let (bytes, trailers) = self.finish();
        let mut frames = Vec::with_capacity(2);
        if !bytes.is_empty() {
            frames.push(BodyFrame::Data(bytes));
        }
        if let Some(trailers) = trailers {
            frames.push(BodyFrame::Trailers(trailers));
        }
        frames
    }
}

/// Typed bounded-buffer policy outcome.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum BodyLimitError {
    /// Appending a frame would exceed the configured bound.
    #[error("body buffer limit {limit} exceeded by attempted size {attempted}")]
    LimitExceeded {
        /// Configured maximum.
        limit: usize,
        /// Size after the attempted append.
        attempted: usize,
    },
    /// A second trailers frame was received.
    #[error("duplicate body trailers")]
    DuplicateTrailers,
    /// Data arrived after trailers.
    #[error("body data arrived after trailers")]
    DataAfterTrailers,
}

impl From<BodyLimitError> for BodyStreamError {
    fn from(error: BodyLimitError) -> Self {
        match error {
            BodyLimitError::LimitExceeded { limit, attempted } => {
                Self::LimitExceeded { limit, attempted }
            }
            BodyLimitError::DuplicateTrailers => Self::DuplicateTrailers,
            BodyLimitError::DataAfterTrailers => Self::DataAfterTrailers,
        }
    }
}

/// Reads a Content-Type charset parameter, including quoted parameter values.
#[must_use]
pub fn content_type_charset(content_type: &str) -> Option<Cow<'_, str>> {
    let mut quoted = false;
    let mut escaped = false;
    content_type
        .split(|character| {
            if std::mem::take(&mut escaped) {
                return false;
            }
            match character {
                '\\' if quoted => escaped = true,
                '"' => quoted = !quoted,
                ';' if !quoted => return true,
                _ => {}
            }
            false
        })
        .skip(1)
        .find_map(|parameter| {
            let (name, value) = parameter.split_once('=')?;
            if !name.trim().eq_ignore_ascii_case("charset") {
                return None;
            }
            let value = value.trim();
            let Some(quoted_value) = value
                .strip_prefix('"')
                .and_then(|value| value.strip_suffix('"'))
            else {
                return Some(Cow::Borrowed(value));
            };
            if !quoted_value.contains('\\') {
                return Some(Cow::Borrowed(quoted_value));
            }
            let mut characters = quoted_value.chars();
            Some(Cow::Owned(
                std::iter::from_fn(|| match characters.next()? {
                    '\\' => characters.next(),
                    character => Some(character),
                })
                .collect(),
            ))
        })
}

/// Decodes an editable Unicode body using its BOM or declared charset.
///
/// Undeclared text defaults to UTF-8. Bare UTF-16 and UTF-32 default to
/// little endian. Returns no text for invalid or unsupported encodings or
/// bodies containing non-text control characters.
pub fn decode_body_text(bytes: &[u8], declared: Option<&str>) -> Option<String> {
    let normalized = declared.map(|value| value.trim().to_ascii_lowercase());
    let text = if bytes.starts_with(&[0xef, 0xbb, 0xbf]) {
        String::from_utf8(bytes[3..].to_vec()).ok()?
    } else if bytes.starts_with(&[0xff, 0xfe, 0x00, 0x00]) {
        decode_utf32(&bytes[4..], true)?
    } else if bytes.starts_with(&[0x00, 0x00, 0xfe, 0xff]) {
        decode_utf32(&bytes[4..], false)?
    } else if bytes.starts_with(&[0xff, 0xfe]) {
        decode_utf16(&bytes[2..], true)?
    } else if bytes.starts_with(&[0xfe, 0xff]) {
        decode_utf16(&bytes[2..], false)?
    } else {
        match normalized.as_deref() {
            Some("utf-16" | "utf-16le") => decode_utf16(bytes, true)?,
            Some("utf-16be") => decode_utf16(bytes, false)?,
            Some("utf-32" | "utf-32le") => decode_utf32(bytes, true)?,
            Some("utf-32be") => decode_utf32(bytes, false)?,
            Some("us-ascii") if bytes.iter().all(u8::is_ascii) => {
                String::from_utf8(bytes.to_vec()).ok()?
            }
            Some("utf-8") | None => String::from_utf8(bytes.to_vec()).ok()?,
            Some(_) => return None,
        }
    };
    text.chars()
        .all(|character| {
            !character.is_control() || matches!(character, '\r' | '\n' | '\t' | '\u{000c}')
        })
        .then_some(text)
}

fn decode_utf16(bytes: &[u8], little_endian: bool) -> Option<String> {
    let (chunks, remainder) = bytes.as_chunks::<2>();
    if !remainder.is_empty() {
        return None;
    }
    let units = chunks.iter().map(|chunk| {
        if little_endian {
            u16::from_le_bytes(*chunk)
        } else {
            u16::from_be_bytes(*chunk)
        }
    });
    char::decode_utf16(units)
        .collect::<Result<String, _>>()
        .ok()
}

fn decode_utf32(bytes: &[u8], little_endian: bool) -> Option<String> {
    let (chunks, remainder) = bytes.as_chunks::<4>();
    if !remainder.is_empty() {
        return None;
    }
    chunks
        .iter()
        .map(|chunk| {
            let value = if little_endian {
                u32::from_le_bytes(*chunk)
            } else {
                u32::from_be_bytes(*chunk)
            };
            char::from_u32(value)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use bytes::Bytes;

    use super::{BodyFrame, BodyLimitError, BodyStream, BoundedBodyBuffer};

    #[test]
    fn limit_rejection_does_not_grow_the_buffer() {
        let mut buffer = BoundedBodyBuffer::new(4);
        buffer
            .push(BodyFrame::Data(Bytes::from_static(b"123")))
            .unwrap();
        assert_eq!(
            buffer.push(BodyFrame::Data(Bytes::from_static(b"45"))),
            Err(BodyLimitError::LimitExceeded {
                limit: 4,
                attempted: 5
            })
        );
        assert_eq!(buffer.len(), 3);
    }

    #[tokio::test]
    async fn stream_completion_preserves_pending_frames_and_errors() {
        let (sender, mut stream) = BodyStream::channel(NonZeroUsize::new(1).unwrap());
        assert!(!stream.is_end_stream());
        sender
            .send(Err(super::BodyStreamError::Failed("test".into())))
            .await
            .unwrap();
        drop(sender);
        assert!(!stream.is_end_stream());
        assert!(stream.recv().await.unwrap().is_err());
        assert!(stream.is_end_stream());
    }

    #[tokio::test]
    async fn body_channel_applies_frame_backpressure() {
        let (sender, mut stream) = BodyStream::channel(NonZeroUsize::new(1).unwrap());
        sender
            .send(Ok(BodyFrame::Data(Bytes::from_static(b"one"))))
            .await
            .unwrap();
        let second = tokio::spawn(async move {
            sender
                .send(Ok(BodyFrame::Data(Bytes::from_static(b"two"))))
                .await
        });
        tokio::task::yield_now().await;
        assert!(!second.is_finished());
        assert_eq!(
            stream.recv().await.unwrap().unwrap(),
            BodyFrame::Data(Bytes::from_static(b"one"))
        );
        second.await.unwrap().unwrap();
        assert_eq!(
            stream.recv().await.unwrap().unwrap(),
            BodyFrame::Data(Bytes::from_static(b"two"))
        );
    }
}
