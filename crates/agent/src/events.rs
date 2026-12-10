//! What a conversation reports while a turn runs.
//!
//! Every front end renders the same events: the full-screen UI, the inline
//! REPL, one-shot chat, the agent and serve mode. Each event is one event of
//! the serve protocol (`gpterminal serve`, schema version 1), so that mode
//! is a translation and nothing more:
//!
//! | Event | serve event | members |
//! | --- | --- | --- |
//! | [`Event::Thinking`] | `thinking` | `delta` |
//! | [`Event::Text`] | `content` | `delta` |
//! | [`Event::ToolStarted`] | `tool_call` | `call_id`, `name`, `args` |
//! | [`Event::ToolOutput`] | `log` | `call_id`, `text` |
//! | [`Event::ToolFinished`] | `tool_result` | `call_id`, `name`, `result`, `is_error` |
//! | [`Event::Retry`] | `log` | `level`, `text` |
//! | [`Event::Usage`] | `usage` | `input_tokens`, `output_tokens`, `cost` |
//! | [`Event::Notice`] | `log` | `level`, `text`, `call_id` for a notice about a call |
//! | [`Event::Finished`] | `done` | `stop_reason`; a turn that ends as `error` sends `error` first |
//!
//! Approval requests are not here: a tool asks the front end's approver
//! directly, between the start and the end of its call.

use std::fmt;
use std::time::Duration;

use gpterminal_ai::{AiError, RetryNotice, StopReason, Usage};

use crate::toolbox::ToolOutcome;

#[cfg(test)]
pub(crate) mod testing;

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// More of the model's reasoning, or of the provider's summary of it,
    /// as it arrives: before the text it leads to, in every round.
    Thinking {
        delta: String,
    },
    /// More of the answer, including what the model says before it calls a
    /// tool.
    Text {
        delta: String,
    },
    /// A tool call is about to run. `arguments` is the JSON text as the
    /// model wrote it and may be invalid.
    ToolStarted {
        id: String,
        name: String,
        arguments: String,
    },
    /// A piece of what a running tool prints, such as command output.
    ToolOutput {
        id: String,
        chunk: String,
    },
    /// The call with this id ended. Every started call finishes, also when
    /// the turn is cancelled.
    ToolFinished {
        id: String,
        name: String,
        outcome: ToolOutcome,
    },
    /// The request failed before any answer arrived and is sent again after
    /// the delay in the notice.
    Retry(RetryNotice),
    /// What one model call used. Sent after each call that reported usage,
    /// failed and cancelled ones included.
    Usage(UsageReport),
    Notice(Notice),
    /// The turn is over; nothing follows it.
    Finished {
        end: TurnEnd,
    },
}

/// Receives the events of a turn, in order. It is called from the task that
/// runs the turn and must not block: a front end that renders elsewhere
/// forwards the event to a channel.
pub trait EventSink: Send + Sync {
    fn emit(&self, event: Event);
}

impl<F: Fn(Event) + Send + Sync> EventSink for F {
    fn emit(&self, event: Event) {
        self(event);
    }
}

/// How a turn ended.
#[derive(Debug, Clone, PartialEq)]
pub enum TurnEnd {
    /// The model finished its answer.
    Complete,
    /// The model stopped before it was finished: the output limit, the
    /// context window, a refusal or a content filter. What it had said is
    /// kept.
    Stopped {
        reason: StopReason,
        /// The provider's own explanation, when it gave one.
        detail: Option<String>,
    },
    /// The turn used every model call it was allowed while the model was
    /// still calling tools. The work done so far is kept.
    RoundCap {
        rounds: u32,
    },
    /// An agent run used every model call `--max-steps` allows before the
    /// model ended it. The work done so far is kept and the run can be
    /// taken up again.
    StepLimit {
        steps: u32,
    },
    Cancelled,
    Failed(AiError),
    /// The message to send was blank. No model was called and nothing was
    /// recorded.
    EmptyMessage,
}

impl TurnEnd {
    /// A name for reports and logs that does not change between versions.
    /// `complete`, `error` and `canceled` are the `stop_reason` values serve
    /// mode has always sent. A blank message is an error to a client: it
    /// asked for something that cannot be done.
    pub fn as_str(&self) -> &'static str {
        match self {
            TurnEnd::Complete => "complete",
            TurnEnd::Stopped { .. } => "stopped",
            TurnEnd::RoundCap { .. } => "round_cap",
            TurnEnd::StepLimit { .. } => "step_limit",
            TurnEnd::Cancelled => "canceled",
            TurnEnd::Failed(_) | TurnEnd::EmptyMessage => "error",
        }
    }

    pub fn is_complete(&self) -> bool {
        matches!(self, TurnEnd::Complete)
    }
}

/// Something the user should know that is neither the answer nor an error.
#[derive(Debug, Clone, PartialEq)]
pub enum Notice {
    /// The model stopped early. The text of the notice is shown beside the
    /// answer and is never stored as part of it.
    Stopped {
        reason: StopReason,
        detail: Option<String>,
    },
    /// The turn ran out of model calls.
    RoundCap { rounds: u32 },
    /// An agent run reached its step limit. `resumable` says whether the
    /// run has a session name to be resumed by; the front end knows whether
    /// it was saved, and says so after this.
    StepLimit { steps: u32, resumable: bool },
    /// The context window is nearly full and the model is now asked for a
    /// summary to replace the conversation. Nothing of that answer is
    /// shown; [`Notice::Compacted`] or [`Notice::CompactionFailed`] follows.
    Compacting,
    /// The conversation was replaced by a summary of itself.
    Compacted {
        /// How many messages the summary stands for.
        messages: usize,
    },
    /// Automatic compaction was due and did not work; the conversation
    /// continues as it was.
    CompactionFailed { reason: String },
    /// A tool reports something about one of its calls that is not the
    /// result: a failed hook, an MCP server that had to be restarted.
    Tool { call_id: String, text: String },
}

/// How much weight a notice carries on screen and in a log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Warning,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Info => "info",
            Level::Warning => "warn",
        }
    }
}

impl Notice {
    pub fn level(&self) -> Level {
        match self {
            Notice::Compacting | Notice::Compacted { .. } => Level::Info,
            Notice::Stopped { .. }
            | Notice::RoundCap { .. }
            | Notice::StepLimit { .. }
            | Notice::CompactionFailed { .. }
            | Notice::Tool { .. } => Level::Warning,
        }
    }
}

impl fmt::Display for Notice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Notice::Stopped { reason, detail } => {
                f.write_str(reason.notice().unwrap_or("the model stopped"))?;
                match detail.as_deref().map(str::trim) {
                    Some(detail) if !detail.is_empty() => write!(f, ": {detail}"),
                    _ => Ok(()),
                }
            }
            Notice::RoundCap { rounds } => write!(
                f,
                "stopped after {}, the limit for one turn; ask to continue",
                model_calls(*rounds)
            ),
            Notice::StepLimit { steps, resumable } => {
                write!(
                    f,
                    "stopped after {}, the step limit of this run (--max-steps)",
                    model_calls(*steps)
                )?;
                if *resumable {
                    f.write_str("; resume its session to go on")?;
                }
                Ok(())
            }
            Notice::Compacting => {
                f.write_str("the context window is nearly full: summarising the conversation")
            }
            Notice::Compacted { messages } => {
                write!(f, "conversation compacted: {messages} messages summarised")
            }
            Notice::CompactionFailed { reason } => {
                write!(f, "could not compact the conversation: {reason}")
            }
            Notice::Tool { text, .. } => f.write_str(text),
        }
    }
}

fn model_calls(count: u32) -> String {
    match count {
        1 => "1 model call".to_owned(),
        count => format!("{count} model calls"),
    }
}

/// Tokens and cost, added up over model calls.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Totals {
    /// How many model calls reported usage.
    pub calls: u32,
    /// The classes are sums; see [`Usage`] for what each one counts.
    pub usage: Usage,
    /// In USD, for the calls a price is known for.
    pub cost: f64,
    /// Calls nobody has a price for. `cost` does not cover them.
    pub unpriced_calls: u32,
}

impl Totals {
    pub(crate) fn add(&mut self, usage: Usage, cost: Option<f64>) {
        self.calls = self.calls.saturating_add(1);
        self.usage.input = self.usage.input.saturating_add(usage.input);
        self.usage.cached_input = self.usage.cached_input.saturating_add(usage.cached_input);
        self.usage.cache_write = self.usage.cache_write.saturating_add(usage.cache_write);
        self.usage.output = self.usage.output.saturating_add(usage.output);
        self.usage.reasoning = self.usage.reasoning.saturating_add(usage.reasoning);
        match cost {
            Some(cost) => self.cost += cost,
            None => self.unpriced_calls = self.unpriced_calls.saturating_add(1),
        }
    }

    /// What was added since `earlier`, a copy of these totals taken before.
    pub(crate) fn since(&self, earlier: &Totals) -> Totals {
        Totals {
            calls: self.calls.saturating_sub(earlier.calls),
            usage: Usage {
                input: self.usage.input.saturating_sub(earlier.usage.input),
                cached_input: self
                    .usage
                    .cached_input
                    .saturating_sub(earlier.usage.cached_input),
                cache_write: self
                    .usage
                    .cache_write
                    .saturating_sub(earlier.usage.cache_write),
                output: self.usage.output.saturating_sub(earlier.usage.output),
                reasoning: self.usage.reasoning.saturating_sub(earlier.usage.reasoning),
            },
            cost: (self.cost - earlier.cost).max(0.0),
            unpriced_calls: self.unpriced_calls.saturating_sub(earlier.unpriced_calls),
        }
    }
}

/// How full the model's context window is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ContextFill {
    /// Tokens the latest request put into the window, its answer included.
    /// Zero until a call has reported usage, and again after a compaction.
    pub used: u64,
    /// The size of the window in tokens: what
    /// [`context_window`](crate::compact::context_window) knows of it.
    pub window: u64,
}

impl ContextFill {
    /// The used share in percent, at most 100.
    pub fn percent(&self) -> u8 {
        if self.window == 0 {
            return 0;
        }
        let percent = self.used.saturating_mul(100) / self.window;
        u8::try_from(percent.min(100)).unwrap_or(100)
    }
}

/// What one model call used, and where that leaves the conversation.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageReport {
    pub model: String,
    pub call: Usage,
    /// In USD; `None` when no price is known for the model at this endpoint.
    pub cost: Option<f64>,
    /// The conversation so far, this call included.
    pub session: Totals,
    pub context: ContextFill,
}

/// What `send` returns: the turn as a whole.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnReport {
    pub end: TurnEnd,
    /// What the model said in the last model call of the turn, trimmed. On a
    /// turn that was cancelled, failed or cut short this is the part that
    /// arrived.
    pub text: String,
    /// Model calls made.
    pub rounds: u32,
    /// Whether the turn left anything in the history. When it did not, the
    /// message that started it was taken out again and can be sent again.
    pub stored: bool,
    /// What the turn used, a compaction it triggered included.
    pub usage: Totals,
    pub duration: Duration,
}
