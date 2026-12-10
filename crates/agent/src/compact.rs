//! Replacing a conversation by a summary of itself.
//!
//! A conversation is append-only, so the one way to make it shorter is to
//! start it again from a summary the model writes. The request for that
//! summary is the conversation itself, with its system prompt and tool list
//! unchanged, plus one instruction; what the model answers becomes the whole
//! history. The prompt lives here because this module is what uses the
//! answer.

use gpterminal_ai::{AiError, Message, MessageRole, StopReason};
use gpterminal_core::error::{Explain, exit};
use gpterminal_core::pricing::release_of;
use tokio_util::sync::CancellationToken;

use crate::events::{ContextFill, Event, EventSink, Notice};
use crate::runner::{Ledger, ModelCall, call_model};

#[cfg(test)]
mod tests;

/// The window assumed for a model the tables below do not list.
pub const DEFAULT_CONTEXT_WINDOW: u64 = 100_000;

/// Context windows in tokens, from the vendors' model pages as of
/// 2026-12-09.
const CONTEXT_WINDOWS: &[(&str, u64)] = &[
    ("claude-fable-5-2", 1_000_000),
    ("claude-fable-5-1", 1_000_000),
    ("claude-fable-5", 1_000_000),
    ("claude-opus-5-5", 1_000_000),
    ("claude-opus-5", 1_000_000),
    ("claude-opus-4-8", 1_000_000),
    ("claude-opus-4-7", 1_000_000),
    ("claude-opus-4-6", 1_000_000),
    ("claude-sonnet-5-5", 1_000_000),
    ("claude-sonnet-5", 1_000_000),
    ("claude-sonnet-4-6", 1_000_000),
    ("claude-haiku-5-5", 1_000_000),
    ("claude-haiku-4-5", 200_000),
];

/// The OpenAI models whose price list has a second card for requests of
/// more than 272,000 input tokens, as of the same day. Their pages give no
/// window size, so what is known is only that the window is larger than
/// that.
const OPENAI_LONG_CONTEXT: &[&str] = &[
    "gpt-6.2-astra",
    "gpt-6.2-sol",
    "gpt-6.1-terra",
    "gpt-6.1-sol",
    "gpt-6-luna",
    "gpt-6-astra",
    "gpt-6-sol",
    "gpt-5.6-sol",
    "gpt-5.6-terra",
    "gpt-5.6-luna",
    "gpt-5.5",
    "gpt-5.4",
];

/// A floor for the window of the [`OPENAI_LONG_CONTEXT`] models, not its
/// size. Compacting against it also keeps a conversation on the cheaper of
/// the two price cards.
const OPENAI_LONG_CONTEXT_FLOOR: u64 = 272_000;

/// Every Gemini 4 model shares one window size.
const GEMINI_4_WINDOW: u64 = 1_048_576;

/// The size of `model`'s context window, or a floor for it where the size
/// is not published. An unknown model gets [`DEFAULT_CONTEXT_WINDOW`]:
/// assuming too little only compacts early, assuming too much lets a
/// request fail for being too long.
pub fn context_window(model: &str) -> u64 {
    let model = model.trim();
    // Gemini ids are accepted with or without the API's `models/` prefix.
    let id = model.strip_prefix("models/").unwrap_or(model);
    // A dated snapshot has the window of its model, by the rule the price
    // table follows: only a date is removed, so `claude-opus-4`, which is
    // not listed, does not get the window of `claude-opus-4-8`.
    [Some(id), release_of(id)]
        .into_iter()
        .flatten()
        .find_map(listed_window)
        .unwrap_or(DEFAULT_CONTEXT_WINDOW)
}

fn listed_window(id: &str) -> Option<u64> {
    if let Some((_, window)) = CONTEXT_WINDOWS.iter().find(|(listed, _)| *listed == id) {
        return Some(*window);
    }
    if OPENAI_LONG_CONTEXT.contains(&id) {
        return Some(OPENAI_LONG_CONTEXT_FLOOR);
    }
    id.starts_with("gemini-4-").then_some(GEMINI_4_WINDOW)
}

/// Whether automatic compaction is due: the latest request used more than
/// 80% of the window.
pub fn is_due(fill: ContextFill) -> bool {
    // Token counts come from providers; no count may overflow the comparison.
    u128::from(fill.used) * 5 > u128::from(fill.window) * 4
}

const INSTRUCTION: &str = "Write a summary of this conversation that can replace it: \
everything above will be removed and the work continues from your summary alone. Cover what \
the user asked for, with their constraints and preferences; what has been done, naming the \
files read or changed and the commands run with their outcomes; the facts and decisions \
established; and what remains to be done, starting with the next step. Keep exact names, \
paths, commands and error messages. Answer with the summary as plain text and call no tool.";

const CONTINUE: &str = "Continue the task from where your summary leaves off.";

/// What happens after the summary is in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Then {
    /// The user speaks next.
    AwaitUser,
    /// The turn that was interrupted for the compaction goes on.
    ContinueTurn,
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum CompactError {
    #[error("there is nothing to compact yet")]
    NothingToCompact,
    #[error("the remote agent keeps this conversation, so it cannot be compacted here")]
    RemoteConversation,
    #[error("the model wrote no usable summary ({})", why(.reason))]
    NoSummary {
        /// Why the answer ended, when that was not a normal end. A call for
        /// a tool is none here: what the model says before one is not a
        /// summary.
        reason: Option<StopReason>,
    },
    #[error("the summary could not be written: {0}")]
    Model(#[from] AiError),
}

fn why(reason: &Option<StopReason>) -> &'static str {
    match reason {
        Some(StopReason::ToolUse) => "it called a tool instead",
        Some(reason) => reason.notice().unwrap_or("its answer was empty"),
        None => "its answer was empty",
    }
}

impl CompactError {
    pub fn is_cancelled(&self) -> bool {
        matches!(self, CompactError::Model(AiError::Cancelled))
    }
}

impl Explain for CompactError {
    fn hint(&self) -> Option<String> {
        match self {
            CompactError::Model(error) => error.hint(),
            CompactError::NoSummary { .. } => {
                Some("start a new conversation with `/clear` if this one is too long".to_owned())
            }
            CompactError::NothingToCompact | CompactError::RemoteConversation => None,
        }
    }

    fn exit_code(&self) -> u8 {
        if self.is_cancelled() {
            exit::INTERRUPTED
        } else {
            exit::FAILURE
        }
    }
}

/// What a compaction did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compaction {
    /// How many messages the summary replaced.
    pub replaced: usize,
    pub summary: String,
}

/// How many messages a summary would replace, or why there is nothing here
/// that one could replace.
fn replaceable(call: &ModelCall<'_>, history: &[Message]) -> Result<usize, CompactError> {
    if call.client.runs_own_tools() {
        return Err(CompactError::RemoteConversation);
    }
    let said = history
        .iter()
        .filter(|message| message.role != MessageRole::System)
        .count();
    if said < 2 {
        return Err(CompactError::NothingToCompact);
    }
    Ok(said)
}

/// Asks the model for a summary of `history` and puts it in the history's
/// place. On any failure the history is left exactly as it was.
pub(crate) async fn compact(
    call: &ModelCall<'_>,
    history: &mut Vec<Message>,
    then: Then,
    ledger: &mut Ledger,
    events: &dyn EventSink,
    cancel: &CancellationToken,
) -> Result<Compaction, CompactError> {
    let said = replaceable(call, history)?;
    summarise(call, history, said, then, ledger, events, cancel).await
}

/// What an automatic compaction came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Automatic {
    /// The window is not nearly full, or there is nothing here that a
    /// summary could replace.
    NotNeeded,
    Done(Compaction),
    /// Said in a notice; the conversation is as it was.
    Failed,
    Cancelled,
}

/// Compacts `history` when the latest request left the window nearly full.
/// The summary takes as long as any answer over the whole conversation and
/// none of it is shown, so a notice says what is going on before it is
/// asked for, and another how it ended.
pub(crate) async fn compact_when_due(
    call: &ModelCall<'_>,
    history: &mut Vec<Message>,
    then: Then,
    ledger: &mut Ledger,
    events: &dyn EventSink,
    cancel: &CancellationToken,
) -> Automatic {
    if !is_due(ledger.context()) {
        return Automatic::NotNeeded;
    }
    let Ok(said) = replaceable(call, history) else {
        return Automatic::NotNeeded;
    };
    events.emit(Event::Notice(Notice::Compacting));
    match summarise(call, history, said, then, ledger, events, cancel).await {
        Ok(done) => {
            events.emit(Event::Notice(Notice::Compacted {
                messages: done.replaced,
            }));
            Automatic::Done(done)
        }
        Err(error) if error.is_cancelled() => Automatic::Cancelled,
        Err(error) => {
            events.emit(Event::Notice(Notice::CompactionFailed {
                reason: error.to_string(),
            }));
            Automatic::Failed
        }
    }
}

async fn summarise(
    call: &ModelCall<'_>,
    history: &mut Vec<Message>,
    said: usize,
    then: Then,
    ledger: &mut Ledger,
    events: &dyn EventSink,
    cancel: &CancellationToken,
) -> Result<Compaction, CompactError> {
    let mut messages = history.clone();
    messages.push(Message::user(INSTRUCTION));
    let reply = call_model(call, messages, ledger, events, cancel, |_| {}).await;
    if let Some(error) = reply.error {
        return Err(error.into());
    }
    // The request offers the conversation's tools, so the model can answer
    // with a call. What it says before one announces the call; taking that
    // for the summary would replace the conversation by one sentence.
    if !reply.turn.tool_calls.is_empty() {
        return Err(CompactError::NoSummary {
            reason: Some(StopReason::ToolUse),
        });
    }
    let summary = reply.turn.text.trim();
    if summary.is_empty() || reply.turn.stop != Some(StopReason::End) {
        return Err(CompactError::NoSummary {
            reason: reply.turn.stop.filter(|stop| *stop != StopReason::End),
        });
    }

    let mut replacement: Vec<Message> = history
        .iter()
        .take_while(|message| message.role == MessageRole::System)
        .cloned()
        .collect();
    replacement.push(Message::user(INSTRUCTION));
    // The summary is stored as plain text: the provider state of the reply
    // belongs to the conversation that is being removed.
    replacement.push(Message::assistant(summary));
    if then == Then::ContinueTurn {
        replacement.push(Message::user(CONTINUE));
    }
    *history = replacement;
    ledger.context_replaced();
    Ok(Compaction {
        replaced: said,
        summary: summary.to_owned(),
    })
}
