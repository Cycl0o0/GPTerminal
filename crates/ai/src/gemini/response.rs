//! The chunks of `streamGenerateContent`, read into stream events.
//!
//! Every chunk is a whole `GenerateContentResponse`: text arrives as
//! fragments to append, a function call arrives complete, and the chunk
//! that carries `finishReason` is the last one of its request.

use serde::Deserialize;
use serde_json::Value;

use super::state::TurnState;
use super::{api_error, printable};
use crate::error::AiError;
use crate::provider::{StreamEvent, ToolCallDelta};
use crate::types::{StopReason, Usage};

#[cfg(test)]
mod tests;

/// The finish reason of a hop that stopped at the per-request output limit
/// with more to come.
const CONTINUATION: &str = "CONTINUATION";

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Chunk {
    candidates: Vec<Candidate>,
    prompt_feedback: Option<PromptFeedback>,
    usage_metadata: Option<UsageMetadata>,
    error: Option<Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Candidate {
    content: CandidateContent,
    finish_reason: Option<String>,
    finish_message: Option<String>,
    continuation_token: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CandidateContent {
    parts: Vec<Part>,
}

/// A part of some other kind (code execution, inline data) has none of
/// these fields and is passed over.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Part {
    text: Option<String>,
    /// The text is a summary of the model's reasoning, not of its answer.
    thought: bool,
    function_call: Option<FunctionCall>,
    thought_signature: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct FunctionCall {
    id: Option<String>,
    name: String,
    args: Option<Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct PromptFeedback {
    block_reason: Option<String>,
    block_reason_message: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct UsageMetadata {
    /// Includes the cached part of the prompt.
    prompt_token_count: u64,
    cached_content_token_count: u64,
    tool_use_prompt_token_count: u64,
    /// Visible output only.
    candidates_token_count: u64,
    /// Billed as output, and not part of `candidates_token_count`.
    thoughts_token_count: u64,
}

impl UsageMetadata {
    fn usage(&self) -> Usage {
        Usage {
            input: self
                .prompt_token_count
                .saturating_sub(self.cached_content_token_count)
                .saturating_add(self.tool_use_prompt_token_count),
            cached_input: self.cached_content_token_count,
            // Implicit caching has no write price.
            cache_write: 0,
            output: self
                .candidates_token_count
                .saturating_add(self.thoughts_token_count),
            reasoning: self.thoughts_token_count,
        }
    }
}

/// How a request ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Finish {
    Stop {
        reason: StopReason,
        detail: Option<String>,
    },
    /// The request hit the per-request output limit before the answer was
    /// complete; sending it again with this token continues the answer.
    Continue(String),
}

impl Finish {
    /// The stop event for this ending. An answer that could have continued
    /// and will not is an answer cut at the limit.
    pub(super) fn into_stop(self) -> StreamEvent {
        match self {
            Finish::Stop { reason, detail } => StreamEvent::Stop { reason, detail },
            Finish::Continue(_) => StreamEvent::Stop {
                reason: StopReason::MaxTokens,
                detail: Some(CONTINUATION.to_owned()),
            },
        }
    }
}

/// Reads the chunks of one answer, across however many requests it takes.
#[derive(Debug, Default)]
pub(super) struct Reader {
    /// Something of the answer itself has arrived: text, reasoning, a call,
    /// or its end. Until then the client may still send the request again,
    /// and any event would close that window, so the state waits.
    begun: bool,
    state: TurnState,
    /// The state changed since it was last sent as an event.
    state_changed: bool,
    calls: usize,
    /// What the hops before the current one used. Each hop is a request of
    /// its own and is billed as one.
    earlier: Usage,
    /// The answer's totals as of the latest chunk, and the ones last sent
    /// as an event. They are sent when a hop ends, not as they arrive: the
    /// receiver keeps the largest count it saw of each class, so a count
    /// that shrinks within a hop (the cached share of the prompt showing up
    /// late takes tokens out of the uncached class) could not be corrected.
    usage: Option<Usage>,
    reported: Option<Usage>,
}

impl Reader {
    /// Appends the events of one chunk to `events` and says whether the
    /// chunk ended its request.
    pub(super) fn read(
        &mut self,
        data: &str,
        events: &mut Vec<StreamEvent>,
    ) -> Result<Option<Finish>, AiError> {
        // The event-stream format has no event without data. A server that
        // sends a bare `data:` line to keep the connection alive said
        // nothing, and nothing was cut off.
        if data.trim().is_empty() {
            return Ok(None);
        }
        let chunk: Chunk = serde_json::from_str(data).map_err(|error| {
            if error.is_eof() {
                // The body ended inside an event. Under chunked encoding
                // the transport reports that itself; a body that is
                // delimited by the close of the connection just stops.
                AiError::network("the response ended in the middle of an event")
            } else {
                // The parser quotes the value it stumbled over, however
                // long.
                AiError::decode("the gemini stream event", printable(&error.to_string()))
            }
        })?;
        if let Some(error) = &chunk.error {
            return Err(api_error::in_stream(error).into());
        }

        // One candidate is the default and nothing here asks for more.
        let candidate = chunk.candidates.into_iter().next().unwrap_or_default();
        let before = events.len();
        for part in candidate.content.parts {
            self.read_part(part, events);
        }
        // A blocked prompt comes without candidates.
        let blocked = chunk.prompt_feedback.and_then(|feedback| {
            let reason = nonempty(feedback.block_reason)?;
            Some(Finish::Stop {
                reason: StopReason::Filtered,
                detail: Some(explained(
                    &format!("prompt blocked: {reason}"),
                    feedback.block_reason_message,
                )),
            })
        });
        let ending = blocked.or_else(|| {
            Some(finish(
                nonempty(candidate.finish_reason)?,
                candidate.finish_message,
                candidate.continuation_token,
            ))
        });
        if let Some(metadata) = &chunk.usage_metadata {
            self.usage = Some(sum(self.earlier, metadata.usage()));
        }

        self.begun |= events.len() > before || ending.is_some();
        if self.begun && self.state_changed && self.state.is_needed() {
            let state = serde_json::to_value(&self.state)
                .map_err(|error| AiError::decode("the gemini turn state", error))?;
            events.push(StreamEvent::ProviderState(state));
            self.state_changed = false;
        }
        if ending.is_some() {
            events.extend(self.unreported_usage());
        }
        Ok(ending)
    }

    /// Call before reading the chunks of a continuation request: what the
    /// answer used so far is what the next hop's usage is added to.
    pub(super) fn start_hop(&mut self) {
        self.earlier = self.usage.unwrap_or_default();
    }

    /// The totals not sent yet. A hop that ends with a finish reason sends
    /// them itself; this is for an answer that ends without one (cancelled,
    /// failed, cut off), whose tokens were used all the same. Before the
    /// answer has begun there is nothing to hand out: a failure may then
    /// still be answered by sending the request again, which any event
    /// before it would rule out.
    pub(super) fn unreported_usage(&mut self) -> Option<StreamEvent> {
        let usage = self
            .usage
            .filter(|usage| self.begun && self.reported != Some(*usage))?;
        self.reported = Some(usage);
        Some(StreamEvent::Usage(usage))
    }

    fn read_part(&mut self, part: Part, events: &mut Vec<StreamEvent>) {
        let signature = nonempty(part.thought_signature);
        if let Some(call) = part.function_call {
            // A call without a name can neither run nor be sent back.
            if call.name.is_empty() {
                return;
            }
            let id = nonempty(call.id);
            events.push(StreamEvent::ToolCall(ToolCallDelta {
                index: Some(self.calls),
                id: id.clone(),
                name: Some(call.name),
                arguments: call.args.map(|args| args.to_string()).unwrap_or_default(),
            }));
            self.calls += 1;
            self.state.push_call(id, signature);
            self.state_changed = true;
        } else if part.thought {
            // A summary is shown and never sent back, so a signature on it
            // has no part to return on.
            if let Some(summary) = nonempty(part.text) {
                events.push(StreamEvent::Reasoning(summary));
            }
        } else if part.text.is_some() || signature.is_some() {
            // A stream delivers the signature of a text answer on a part
            // whose text is empty, which is recorded as a part all the same.
            let text = part.text.unwrap_or_default();
            self.state.push_text(text.len(), signature);
            self.state_changed = true;
            if !text.is_empty() {
                events.push(StreamEvent::Text(text));
            }
        }
    }
}

fn finish(reason: String, message: Option<String>, token: Option<String>) -> Finish {
    let (stop, detail) = match reason.as_str() {
        "STOP" => (StopReason::End, None),
        // Reaching `maxOutputTokens` also comes with a continuation token,
        // but that is the cap of the whole answer, not of one request.
        "MAX_TOKENS" => (StopReason::MaxTokens, None),
        CONTINUATION => match nonempty(token) {
            Some(token) => return Finish::Continue(token),
            None => (StopReason::MaxTokens, Some(CONTINUATION.to_owned())),
        },
        "SAFETY"
        | "RECITATION"
        | "LANGUAGE"
        | "BLOCKLIST"
        | "PROHIBITED_CONTENT"
        | "SPII"
        | "ESCALATION"
        | "PUP_LIMITED_DISABLED" => (StopReason::Filtered, Some(explained(&reason, message))),
        // A function call the model got wrong, a missing thought signature,
        // a failure on Google's side, and whatever is added later.
        _ => (StopReason::Other, Some(explained(&reason, message))),
    };
    Finish::Stop {
        reason: stop,
        detail,
    }
}

/// The API's word for a stop, with its explanation when it gave one.
fn explained(reason: &str, message: Option<String>) -> String {
    match nonempty(message) {
        Some(message) => printable(&format!("{reason}: {message}")),
        None => printable(reason),
    }
}

fn nonempty(text: Option<String>) -> Option<String> {
    text.filter(|text| !text.is_empty())
}

fn sum(a: Usage, b: Usage) -> Usage {
    Usage {
        input: a.input.saturating_add(b.input),
        cached_input: a.cached_input.saturating_add(b.cached_input),
        cache_write: a.cache_write.saturating_add(b.cache_write),
        output: a.output.saturating_add(b.output),
        reasoning: a.reasoning.saturating_add(b.reasoning),
    }
}
