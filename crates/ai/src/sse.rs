//! Server-sent events, decoded from a byte stream.
//!
//! Network chunks end anywhere: in the middle of a line, between the two
//! bytes of a CRLF, inside a multi-byte character. The decoder therefore
//! works on bytes, cuts lines at the terminators (which never occur inside a
//! UTF-8 sequence) and only then reads a line as text.
//!
//! Only the fields the provider APIs use are kept: `event` and `data`.
//! Comment lines, `id`, `retry` and unknown fields are skipped, however many
//! arrive in a row; servers send comments as keep-alives.
//!
//! An event that does not end is not buffered without end: past
//! [`MAX_EVENT_BYTES`] the body is given up as something other than an
//! event stream.

use std::collections::VecDeque;

use futures_util::{Stream, StreamExt, stream};

use crate::error::AiError;

#[cfg(test)]
mod tests;

/// The most one event may hold before it ends. The largest events of the
/// provider APIs are one answer as JSON, a small fraction of this. A body
/// that runs past it without completing an event is no event stream (a
/// download, a page that never ends), and nothing else bounds what a wrong
/// address may send.
pub const MAX_EVENT_BYTES: usize = 32 * 1024 * 1024;

/// An event grew past [`MAX_EVENT_BYTES`] without ending.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("an event is longer than {} MiB", MAX_EVENT_BYTES / (1024 * 1024))]
pub struct EventTooLong;

impl From<EventTooLong> for AiError {
    fn from(error: EventTooLong) -> AiError {
        AiError::decode("the event stream", error)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    /// The `event:` name; `None` for the data-only framing of OpenAI Chat
    /// Completions and Gemini.
    pub event: Option<String>,
    /// The `data:` lines, joined with a newline.
    pub data: String,
}

#[derive(Debug)]
pub struct SseDecoder {
    /// The bytes of the line in progress.
    line: Vec<u8>,
    event: Option<String>,
    data: Option<String>,
    /// The last chunk ended with a carriage return; a line feed that opens
    /// the next chunk belongs to the same line ending.
    after_cr: bool,
    seen_first_line: bool,
    /// How many bytes the event in progress may hold.
    limit: usize,
}

impl Default for SseDecoder {
    fn default() -> SseDecoder {
        SseDecoder::new()
    }
}

impl SseDecoder {
    pub fn new() -> SseDecoder {
        SseDecoder {
            line: Vec::new(),
            event: None,
            data: None,
            after_cr: false,
            seen_first_line: false,
            limit: MAX_EVENT_BYTES,
        }
    }

    /// Takes the next bytes of the stream and returns the events they
    /// completed. Fails once the event in progress holds more than
    /// [`MAX_EVENT_BYTES`]; what was buffered of it is dropped, and the
    /// stream cannot be read any further.
    pub fn feed(&mut self, chunk: &[u8]) -> Result<Vec<SseEvent>, EventTooLong> {
        let mut events = Vec::new();
        let mut rest = chunk;
        if self.after_cr && !rest.is_empty() {
            self.after_cr = false;
            if rest[0] == b'\n' {
                rest = &rest[1..];
            }
        }
        while let Some(end) = rest.iter().position(|byte| matches!(byte, b'\n' | b'\r')) {
            self.line.extend_from_slice(&rest[..end]);
            let terminator = rest[end];
            rest = &rest[end + 1..];
            if terminator == b'\r' {
                match rest.first() {
                    Some(b'\n') => rest = &rest[1..],
                    Some(_) => {}
                    None => self.after_cr = true,
                }
            }
            let line = std::mem::take(&mut self.line);
            events.extend(self.end_line(&line));
            self.check_size()?;
        }
        self.line.extend_from_slice(rest);
        self.check_size()?;
        Ok(events)
    }

    /// An event is held as its unfinished line and the data lines before
    /// it. Lines that carry no data are dropped as they end, so keep-alive
    /// comments never add up.
    fn check_size(&mut self) -> Result<(), EventTooLong> {
        let held = self.line.len() + self.data.as_ref().map_or(0, String::len);
        if held <= self.limit {
            return Ok(());
        }
        self.line = Vec::new();
        self.data = None;
        Err(EventTooLong)
    }

    /// Call when the byte stream has ended. An event the server did not
    /// terminate with a blank line is still delivered: some servers close
    /// the connection right after their last `data:` line.
    pub fn finish(&mut self) -> Option<SseEvent> {
        let line = std::mem::take(&mut self.line);
        let completed = if line.is_empty() {
            None
        } else {
            self.end_line(&line)
        };
        completed.or_else(|| self.dispatch())
    }

    fn end_line(&mut self, mut line: &[u8]) -> Option<SseEvent> {
        if !self.seen_first_line {
            self.seen_first_line = true;
            line = line.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(line);
        }
        if line.is_empty() {
            return self.dispatch();
        }
        let line = String::from_utf8_lossy(line);
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (&*line, ""),
        };
        match field {
            "event" => self.event = Some(value.to_owned()).filter(|name| !name.is_empty()),
            "data" => match &mut self.data {
                Some(data) => {
                    data.push('\n');
                    data.push_str(value);
                }
                None => self.data = Some(value.to_owned()),
            },
            _ => {}
        }
        None
    }

    /// A blank line ends an event. Without a `data:` line there is nothing
    /// to deliver, and the event name does not carry over to the next one.
    fn dispatch(&mut self) -> Option<SseEvent> {
        let event = self.event.take();
        self.data.take().map(|data| SseEvent { event, data })
    }
}

/// Decodes a stream of byte chunks, such as `reqwest::Response::bytes_stream`,
/// into events. An error of the underlying stream, or an event that is
/// [too long](EventTooLong), ends the stream as its last item.
pub fn events<S, B, E>(bytes: S) -> impl Stream<Item = Result<SseEvent, AiError>>
where
    S: Stream<Item = Result<B, E>>,
    B: AsRef<[u8]>,
    E: Into<AiError>,
{
    struct State<S> {
        bytes: std::pin::Pin<Box<S>>,
        decoder: SseDecoder,
        ready: VecDeque<SseEvent>,
        ended: bool,
    }

    let state = State {
        bytes: Box::pin(bytes),
        decoder: SseDecoder::new(),
        ready: VecDeque::new(),
        ended: false,
    };
    stream::unfold(state, |mut state| async move {
        loop {
            if let Some(event) = state.ready.pop_front() {
                return Some((Ok(event), state));
            }
            if state.ended {
                return None;
            }
            let failure = match state.bytes.next().await {
                Some(Ok(chunk)) => match state.decoder.feed(chunk.as_ref()) {
                    Ok(events) => {
                        state.ready.extend(events);
                        continue;
                    }
                    Err(too_long) => too_long.into(),
                },
                Some(Err(error)) => error.into(),
                None => {
                    state.ended = true;
                    state.ready.extend(state.decoder.finish());
                    continue;
                }
            };
            state.ended = true;
            return Some((Err(failure), state));
        }
    })
}
