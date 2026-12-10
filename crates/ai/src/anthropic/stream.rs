//! The server-sent events of one response, as [`StreamEvent`]s.
//!
//! A response is a `message_start`, then content blocks, each opened,
//! filled by deltas and closed, then one or more `message_delta` with the
//! stop reason and the running usage, then `message_stop`. `ping` events
//! come at any point, an `error` event can come instead of any other, and
//! the API reserves the right to add event, block and delta types, which
//! are skipped.

use std::collections::{HashMap, VecDeque};
use std::pin::Pin;

use bytes::Bytes;
use futures_util::{Stream, StreamExt, stream};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use super::error::{self, WireError};
use super::ordered::OrderedJson;
use super::state::{StateBlock, TEXT_SEPARATOR, TurnState};
use crate::error::AiError;
use crate::provider::{EventStream, StreamEvent, ToolCallDelta};
use crate::sse::{SseDecoder, SseEvent};
use crate::types::{StopReason, Usage};

#[cfg(test)]
mod tests;

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireEvent {
    MessageStart {
        message: WireMessageStart,
    },
    ContentBlockStart {
        index: usize,
        content_block: WireBlock,
    },
    ContentBlockDelta {
        index: usize,
        delta: WireDelta,
    },
    ContentBlockStop {
        index: usize,
    },
    MessageDelta {
        delta: WireMessageDelta,
        #[serde(default)]
        usage: Option<WireUsage>,
    },
    MessageStop,
    Error {
        error: WireError,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
struct WireMessageStart {
    #[serde(default)]
    usage: Option<WireUsage>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireBlock {
    Text {
        #[serde(default)]
        text: String,
    },
    Thinking {
        #[serde(default)]
        thinking: String,
        #[serde(default)]
        signature: String,
    },
    RedactedThinking {
        data: String,
    },
    ToolUse {
        id: String,
        name: String,
        #[serde(default)]
        input: Option<OrderedJson>,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireDelta {
    TextDelta {
        text: String,
    },
    ThinkingDelta {
        thinking: String,
    },
    SignatureDelta {
        signature: String,
    },
    InputJsonDelta {
        partial_json: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
struct WireMessageDelta {
    #[serde(default)]
    stop_reason: Option<String>,
    #[serde(default)]
    stop_details: Option<WireStopDetails>,
}

/// Present on a refusal only, and even then either field may be null.
#[derive(Debug, Deserialize)]
struct WireStopDetails {
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    explanation: Option<String>,
}

/// Every count is a running total for the response. `message_start` has
/// the input classes, `message_delta` the output as it grows.
#[derive(Debug, Deserialize)]
struct WireUsage {
    #[serde(default)]
    input_tokens: Option<u64>,
    #[serde(default)]
    cache_creation_input_tokens: Option<u64>,
    #[serde(default)]
    cache_read_input_tokens: Option<u64>,
    #[serde(default)]
    output_tokens: Option<u64>,
    #[serde(default)]
    output_tokens_details: Option<WireOutputDetails>,
}

#[derive(Debug, Deserialize)]
struct WireOutputDetails {
    #[serde(default)]
    thinking_tokens: Option<u64>,
}

impl From<WireUsage> for Usage {
    fn from(usage: WireUsage) -> Usage {
        Usage {
            // Already exclusive of the cache classes, unlike OpenAI's count.
            input: usage.input_tokens.unwrap_or(0),
            cached_input: usage.cache_read_input_tokens.unwrap_or(0),
            cache_write: usage.cache_creation_input_tokens.unwrap_or(0),
            output: usage.output_tokens.unwrap_or(0),
            reasoning: usage
                .output_tokens_details
                .and_then(|details| details.thinking_tokens)
                .unwrap_or(0),
        }
    }
}

/// A content block that has been opened and not yet closed.
#[derive(Debug)]
enum OpenBlock {
    Text {
        len: usize,
    },
    Thinking {
        thinking: String,
        signature: String,
    },
    RedactedThinking {
        data: String,
    },
    ToolUse {
        /// The position of the call among the calls of the response.
        call: usize,
        /// The input, when the block arrived with it instead of being
        /// followed by deltas.
        whole_input: Option<String>,
    },
    /// A block type this client has no use for.
    Other,
}

/// Turns the bytes of one response into [`StreamEvent`]s.
#[derive(Debug, Default)]
pub(super) struct Decoder {
    framing: SseDecoder,
    open: HashMap<usize, OpenBlock>,
    /// The closed blocks, in order: what the turn must look like when it is
    /// sent back.
    layout: TurnState,
    /// How many blocks the layout had when the caller last got it.
    reported_blocks: usize,
    /// The usage `message_start` reports, kept until the first piece of the
    /// model's response is passed on. A response that fails before that can
    /// be sent again, and any event delivered would rule that out (see
    /// [`Provider::stream`](crate::provider::Provider::stream)).
    held_usage: Option<Usage>,
    wrote_text: bool,
    wrote_reasoning: bool,
    calls: usize,
    stop: Option<(StopReason, Option<String>)>,
    finished: bool,
}

impl Decoder {
    /// True once `message_stop` has been seen; nothing after it matters.
    pub(super) fn is_finished(&self) -> bool {
        self.finished
    }

    /// Takes the next bytes of the body and adds what they completed to
    /// `out`, also when an event further on in the same bytes fails.
    pub(super) fn feed(
        &mut self,
        chunk: &[u8],
        out: &mut VecDeque<StreamEvent>,
    ) -> Result<(), AiError> {
        for event in self.framing.feed(chunk)? {
            if self.finished {
                break;
            }
            let wire = parse(&event).map_err(unreadable)?;
            self.apply(wire, out)?;
        }
        Ok(())
    }

    /// The body ended. A response whose stop reason had arrived is complete
    /// even if the closing `message_stop` never came; any other is cut off,
    /// which the caller sees from the missing stop event.
    pub(super) fn end_of_body(&mut self, out: &mut VecDeque<StreamEvent>) -> Result<(), AiError> {
        if self.finished {
            return Ok(());
        }
        if let Some(event) = self.framing.finish() {
            match parse(&event) {
                Ok(wire) => self.apply(wire, out)?,
                // The body ended inside this event. That is a response cut
                // off like any other, not one that cannot be read.
                Err(error) if error.is_eof() => {}
                Err(error) => return Err(unreadable(error)),
            }
        }
        if self.stop.is_some() {
            self.finish(out);
        }
        Ok(())
    }

    fn apply(&mut self, wire: WireEvent, out: &mut VecDeque<StreamEvent>) -> Result<(), AiError> {
        match wire {
            WireEvent::MessageStart { message } => {
                self.held_usage = message.usage.map(Usage::from);
            }
            WireEvent::ContentBlockStart {
                index,
                content_block,
            } => self.open_block(index, content_block, out),
            WireEvent::ContentBlockDelta { index, delta } => self.delta(index, delta, out),
            WireEvent::ContentBlockStop { index } => self.close_block(index, out),
            WireEvent::MessageDelta { delta, usage } => {
                if let Some(usage) = usage {
                    self.emit(StreamEvent::Usage(usage.into()), out);
                }
                if let Some(reason) = delta.stop_reason {
                    self.stop = Some(stop_reason(&reason, delta.stop_details));
                }
            }
            WireEvent::MessageStop => self.finish(out),
            WireEvent::Error { error } => return Err(error::in_stream(error)),
            WireEvent::Other => {}
        }
        Ok(())
    }

    /// Passes an event on, behind the usage that was waiting for the first.
    fn emit(&mut self, event: StreamEvent, out: &mut VecDeque<StreamEvent>) {
        out.extend(self.held_usage.take().map(StreamEvent::Usage));
        out.push_back(event);
    }

    fn finish(&mut self, out: &mut VecDeque<StreamEvent>) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.report_layout(out);
        let (reason, detail) = self.stop.take().unwrap_or((StopReason::Other, None));
        self.emit(StreamEvent::Stop { reason, detail }, out);
    }

    /// Gives the caller the layout as it stands, unless it has it already
    /// or the turn is one a message is rebuilt as without any state.
    fn report_layout(&mut self, out: &mut VecDeque<StreamEvent>) {
        if self.layout.blocks.len() > self.reported_blocks && !self.layout.is_plain() {
            self.reported_blocks = self.layout.blocks.len();
            self.emit(StreamEvent::ProviderState(self.layout.to_value()), out);
        }
    }

    fn open_block(&mut self, index: usize, block: WireBlock, out: &mut VecDeque<StreamEvent>) {
        let open = match block {
            WireBlock::Text { text } => {
                let mut len = 0;
                self.text(&mut len, text, out);
                OpenBlock::Text { len }
            }
            WireBlock::Thinking {
                thinking,
                signature,
            } => {
                self.reasoning(true, &thinking, out);
                OpenBlock::Thinking {
                    thinking,
                    signature,
                }
            }
            WireBlock::RedactedThinking { data } => OpenBlock::RedactedThinking { data },
            WireBlock::ToolUse { id, name, input } => {
                let call = self.calls;
                self.calls += 1;
                self.emit(
                    StreamEvent::ToolCall(ToolCallDelta {
                        index: Some(call),
                        id: Some(id),
                        name: Some(name),
                        arguments: String::new(),
                    }),
                    out,
                );
                OpenBlock::ToolUse {
                    call,
                    // The block opens with `"input": {}` and the real input
                    // follows in deltas. Only an input that is already
                    // there is worth keeping.
                    whole_input: input
                        .filter(|input| !input.is_empty_object())
                        .and_then(|input| serde_json::to_string(&input).ok()),
                }
            }
            WireBlock::Other => OpenBlock::Other,
        };
        self.open.insert(index, open);
    }

    fn delta(&mut self, index: usize, delta: WireDelta, out: &mut VecDeque<StreamEvent>) {
        let Some(mut block) = self.open.remove(&index) else {
            return;
        };
        match (&mut block, delta) {
            (OpenBlock::Text { len }, WireDelta::TextDelta { text }) => self.text(len, text, out),
            (OpenBlock::Thinking { thinking, .. }, WireDelta::ThinkingDelta { thinking: more }) => {
                self.reasoning(thinking.is_empty(), &more, out);
                thinking.push_str(&more);
            }
            (
                OpenBlock::Thinking { signature, .. },
                WireDelta::SignatureDelta { signature: more },
            ) => {
                signature.push_str(&more);
            }
            // The first delta of a call is documented as an empty string,
            // which says nothing about an input that came with the block.
            (
                OpenBlock::ToolUse { call, whole_input },
                WireDelta::InputJsonDelta { partial_json },
            ) if !partial_json.is_empty() => {
                *whole_input = None;
                self.emit(
                    StreamEvent::ToolCall(ToolCallDelta {
                        index: Some(*call),
                        arguments: partial_json,
                        ..ToolCallDelta::default()
                    }),
                    out,
                );
            }
            _ => {}
        }
        self.open.insert(index, block);
    }

    fn close_block(&mut self, index: usize, out: &mut VecDeque<StreamEvent>) {
        let closed = match self.open.remove(&index) {
            Some(OpenBlock::Text { len }) if len > 0 => StateBlock::Text { len },
            // Without its signature a thinking block cannot be sent back.
            // With one it is kept even when its text is empty: the
            // reasoning is in the signature.
            Some(OpenBlock::Thinking {
                thinking,
                signature,
            }) if !signature.is_empty() => StateBlock::Thinking {
                thinking,
                signature,
            },
            Some(OpenBlock::RedactedThinking { data }) => StateBlock::RedactedThinking { data },
            Some(OpenBlock::ToolUse { call, whole_input }) => {
                if let Some(arguments) = whole_input {
                    self.emit(
                        StreamEvent::ToolCall(ToolCallDelta {
                            index: Some(call),
                            arguments,
                            ..ToolCallDelta::default()
                        }),
                        out,
                    );
                }
                StateBlock::ToolUse
            }
            _ => return,
        };
        let holds_thinking = matches!(
            closed,
            StateBlock::Thinking { .. } | StateBlock::RedactedThinking { .. }
        );
        self.layout.blocks.push(closed);
        // Reported with each thinking block and not only at the end: a turn
        // stopped half way is stored with the thinking it had received, in
        // its place among the blocks before it. Text and calls need no
        // report of their own, because the rebuild puts whatever the layout
        // does not cover yet behind it, and one after every block would
        // serialise every signature of the turn once per block.
        if holds_thinking {
            self.report_layout(out);
        }
    }

    /// Passes text on. The first text of a later text block is set off from
    /// the block before it, which the API delivers without anything between.
    fn text(&mut self, block_len: &mut usize, text: String, out: &mut VecDeque<StreamEvent>) {
        if text.is_empty() {
            return;
        }
        let starts_later_block = *block_len == 0 && self.wrote_text;
        *block_len += text.len();
        self.wrote_text = true;
        let text = if starts_later_block {
            format!("{TEXT_SEPARATOR}{text}")
        } else {
            text
        };
        self.emit(StreamEvent::Text(text), out);
    }

    fn reasoning(&mut self, starts_block: bool, text: &str, out: &mut VecDeque<StreamEvent>) {
        if text.is_empty() {
            return;
        }
        let starts_later_block = starts_block && self.wrote_reasoning;
        self.wrote_reasoning = true;
        let text = if starts_later_block {
            format!("{TEXT_SEPARATOR}{text}")
        } else {
            text.to_owned()
        };
        self.emit(StreamEvent::Reasoning(text), out);
    }
}

/// The payload names its own type; the `event:` line only repeats it.
fn parse(event: &SseEvent) -> Result<WireEvent, serde_json::Error> {
    serde_json::from_str(&event.data)
}

fn unreadable(error: serde_json::Error) -> AiError {
    AiError::decode("the anthropic stream event", error)
}

fn stop_reason(reason: &str, details: Option<WireStopDetails>) -> (StopReason, Option<String>) {
    match reason {
        "end_turn" | "stop_sequence" => (StopReason::End, None),
        "tool_use" => (StopReason::ToolUse, None),
        "max_tokens" => (StopReason::MaxTokens, None),
        "model_context_window_exceeded" => (StopReason::ContextWindow, None),
        // The explanation is written for the user; the category is the
        // classifier's one-word name and better than nothing.
        "refusal" => (
            StopReason::Refusal,
            details.and_then(|details| details.explanation.or(details.category)),
        ),
        // `pause_turn` belongs to server-side tools, which are not offered.
        other => (StopReason::Other, Some(other.to_owned())),
    }
}

/// The events of `response`, until the response ends, fails or `cancel`
/// fires.
pub(super) fn events(response: reqwest::Response, cancel: CancellationToken) -> EventStream {
    struct State {
        /// `None` once nothing more is to be read; dropping the body is
        /// what closes the connection.
        body: Option<Pin<Box<dyn Stream<Item = reqwest::Result<Bytes>> + Send>>>,
        decoder: Decoder,
        ready: VecDeque<StreamEvent>,
        /// What ended the response early. It is delivered after the events
        /// that were read before it.
        failure: Option<AiError>,
        cancel: CancellationToken,
    }

    enum Next {
        Cancelled,
        Chunk(Option<reqwest::Result<Bytes>>),
    }

    let state = State {
        body: Some(Box::pin(response.bytes_stream())),
        decoder: Decoder::default(),
        ready: VecDeque::new(),
        failure: None,
        cancel,
    };
    Box::pin(stream::unfold(state, |mut state| async move {
        loop {
            if let Some(event) = state.ready.pop_front() {
                return Some((Ok(event), state));
            }
            if let Some(failure) = state.failure.take() {
                return Some((Err(failure), state));
            }
            let body = state.body.as_mut()?;
            let next = tokio::select! {
                biased;
                () = state.cancel.cancelled() => Next::Cancelled,
                chunk = body.next() => Next::Chunk(chunk),
            };
            let read = match next {
                Next::Cancelled => Err(AiError::Cancelled),
                Next::Chunk(Some(Err(error))) => Err(error.into()),
                Next::Chunk(Some(Ok(chunk))) => state.decoder.feed(&chunk, &mut state.ready),
                Next::Chunk(None) => {
                    state.body = None;
                    state.decoder.end_of_body(&mut state.ready)
                }
            };
            state.failure = read.err();
            if state.failure.is_some() || state.decoder.is_finished() {
                state.body = None;
            }
        }
    }))
}
