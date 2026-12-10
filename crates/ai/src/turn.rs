//! Folds the events of one response into a finished assistant turn.
//!
//! Every caller that streams a model goes through [`TurnBuilder`], so the
//! rules for assembling tool calls live in one place.

use std::hash::{BuildHasher, Hasher, RandomState};

use gpterminal_core::settings::ProviderKind;
use serde_json::Value;

use crate::provider::{StreamEvent, ToolCallDelta};
use crate::types::{Message, ProviderState, StopReason, ToolCall, Usage};

#[cfg(test)]
mod tests;

/// One assistant turn, complete or as far as it got.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Turn {
    pub text: String,
    pub reasoning: String,
    /// In the order the model made them. Every call has an id and arguments
    /// (`{}` when the model sent none); the arguments of a call cut off by
    /// the output limit are kept as they arrived.
    pub tool_calls: Vec<ToolCall>,
    /// `None` when the provider reported nothing.
    pub usage: Option<Usage>,
    /// `None` when the stream ended without a stop event: the turn was
    /// cancelled, failed, or the connection was lost.
    pub stop: Option<StopReason>,
    /// The provider's own word for the stop, or its explanation.
    pub stop_detail: Option<String>,
    pub provider_state: Option<Value>,
}

impl Turn {
    /// True when the model stopped on its own account, whatever the reason.
    pub fn is_complete(&self) -> bool {
        self.stop.is_some()
    }

    /// True when the model neither said nor called anything. Such a turn is
    /// not stored: an empty assistant message makes the next request invalid.
    pub fn is_empty(&self) -> bool {
        self.text.is_empty() && self.tool_calls.is_empty()
    }

    /// The assistant message for the history, with the replay state tagged
    /// as belonging to `provider`.
    pub fn into_message(self, provider: ProviderKind) -> Message {
        Message {
            provider_state: self
                .provider_state
                .map(|data| ProviderState::new(provider, data)),
            ..Message::assistant_tool_calls(self.text, self.tool_calls)
        }
    }
}

#[derive(Debug, Default)]
pub struct TurnBuilder {
    text: String,
    reasoning: String,
    calls: Vec<PendingCall>,
    /// The call the last fragment went to; a fragment without an index
    /// continues it.
    current: Option<usize>,
    usage: Option<Usage>,
    stop: Option<StopReason>,
    stop_detail: Option<String>,
    provider_state: Option<Value>,
}

#[derive(Debug)]
struct PendingCall {
    index: Option<usize>,
    /// Sort key: the provider's index, or the arrival position without one.
    order: usize,
    id: String,
    name: String,
    arguments: String,
}

impl TurnBuilder {
    pub fn new() -> TurnBuilder {
        TurnBuilder::default()
    }

    pub fn push(&mut self, event: &StreamEvent) {
        match event {
            StreamEvent::Text(delta) => self.text.push_str(delta),
            StreamEvent::Reasoning(delta) => self.reasoning.push_str(delta),
            StreamEvent::ToolCall(delta) => self.push_tool_call(delta),
            // The service's own tools are shown as they happen and are not
            // part of the turn we store.
            StreamEvent::ServerToolStart { .. } | StreamEvent::ServerToolResult { .. } => {}
            StreamEvent::ProviderState(state) => self.provider_state = Some(state.clone()),
            StreamEvent::Usage(usage) => self.usage.get_or_insert_default().merge(*usage),
            StreamEvent::Stop { reason, detail } => {
                self.stop = Some(*reason);
                self.stop_detail = detail.clone();
            }
        }
    }

    fn push_tool_call(&mut self, delta: &ToolCallDelta) {
        let id = delta.id.as_deref().filter(|id| !id.is_empty());
        let name = delta.name.as_deref().filter(|name| !name.is_empty());
        // An id names its call for good, so a fragment that brings a known
        // one continues that call wherever it arrives: some servers tag
        // every fragment and interleave the fragments of parallel calls.
        let known = id.and_then(|id| self.calls.iter().position(|call| call.id == id));
        let open = known.or_else(|| {
            let open = match delta.index {
                Some(index) => self
                    .calls
                    .iter()
                    .rposition(|call| call.index == Some(index)),
                None => self.current,
            };
            open.filter(|slot| !self.calls[*slot].is_other_call(id, name))
        });
        let slot = open.unwrap_or_else(|| {
            self.calls.push(PendingCall {
                index: delta.index,
                order: delta.index.unwrap_or(self.calls.len()),
                id: String::new(),
                name: String::new(),
                arguments: String::new(),
            });
            self.calls.len() - 1
        });
        let call = &mut self.calls[slot];
        if let Some(id) = id {
            call.id = id.to_owned();
        }
        if let Some(name) = name {
            call.name = name.to_owned();
        }
        call.arguments.push_str(&delta.arguments);
        self.current = Some(slot);
    }

    /// The turn as it stands. Call it when the stream has ended, or earlier
    /// to keep what arrived before a cancellation or a failure.
    pub fn finish(self) -> Turn {
        let mut calls = self.calls;
        calls.sort_by_key(|call| call.order);
        // A fragment that carried neither a name nor arguments names nothing
        // that could run.
        calls.retain(|call| !(call.name.is_empty() && call.arguments.trim().is_empty()));

        let mut id_seed = None;
        let tool_calls: Vec<ToolCall> = calls
            .into_iter()
            .enumerate()
            .map(|(position, call)| ToolCall {
                id: if call.id.is_empty() {
                    let seed = *id_seed.get_or_insert_with(random_seed);
                    format!("call_{seed:016x}_{position}")
                } else {
                    call.id
                },
                name: call.name,
                arguments: if call.arguments.trim().is_empty() {
                    "{}".to_owned()
                } else {
                    call.arguments
                },
            })
            .collect();

        // Not every API has a stop reason of its own for tool calls (Gemini
        // and the OpenAI Responses API report a plain finish), and some
        // compatible servers say `stop` regardless. The calls themselves are
        // the signal.
        let stop = match self.stop {
            Some(StopReason::End) if !tool_calls.is_empty() => Some(StopReason::ToolUse),
            Some(StopReason::ToolUse) if tool_calls.is_empty() => Some(StopReason::End),
            other => other,
        };

        Turn {
            text: self.text,
            reasoning: self.reasoning,
            tool_calls,
            usage: self.usage,
            stop,
            stop_detail: self.stop_detail,
            provider_state: self.provider_state,
        }
    }
}

impl PendingCall {
    /// Whether a fragment with this id and name starts another call instead
    /// of continuing this one. The index alone cannot tell: some servers
    /// send none, others repeat the same one for every call, and merging
    /// two calls yields one call whose arguments are two JSON documents.
    fn is_other_call(&self, id: Option<&str>, name: Option<&str>) -> bool {
        // An id never changes while a call streams.
        if let Some(id) = id
            && !self.id.is_empty()
        {
            return self.id != id;
        }
        // Without ids the name is the only sign. A server may repeat the
        // name on every fragment of one call, so a name starts a new call
        // only when this one is finished: its arguments are a whole JSON
        // value, or it has none and is called something else.
        let Some(name) = name else {
            return false;
        };
        if self.name.is_empty() {
            return false;
        }
        let arguments = self.arguments.trim();
        if arguments.is_empty() {
            self.name != name
        } else {
            serde_json::from_str::<serde::de::IgnoredAny>(arguments).is_ok()
        }
    }
}

/// Ids made up for calls that arrived without one must not repeat within a
/// conversation, because a tool result is matched to its call by id. The
/// standard library's hasher keys are the one source of randomness available
/// without a dependency.
fn random_seed() -> u64 {
    RandomState::new().build_hasher().finish()
}
