//! A scripted provider for tests.
//!
//! Queue one [`Reply`] per expected model call; each call takes the next
//! reply and is recorded, so a test can check what was sent. A call that
//! finds the queue empty fails instead of inventing an answer, and every
//! stream ends, so a loop under test cannot spin forever.
//!
//! For a test of retries: [`Reply::failure`] fails the call itself and
//! `Reply::new().fails_with(..)` fails the stream with its first item. Both
//! are inside the retry window of [`Provider::stream`]; a reply with events
//! before `fails_with` is past it.
//!
//! ```
//! use gpterminal_ai::fake::{FakeProvider, Reply};
//!
//! let provider = FakeProvider::new();
//! provider.reply(Reply::new().text("Let me look.").tool_call("call_1", "read_file", r#"{"path":"a"}"#));
//! provider.reply(Reply::new().text("It is empty."));
//! ```

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio_util::sync::CancellationToken;

use async_trait::async_trait;
use futures_util::{StreamExt, stream};
use gpterminal_core::settings::ProviderKind;

use crate::error::AiError;
use crate::provider::{EventStream, Provider, StreamEvent, ToolCallDelta};
use crate::types::{ChatRequest, StopReason, ToolCall, Usage};

#[cfg(test)]
mod tests;

/// What the provider answers to one model call.
#[derive(Debug, Clone)]
pub struct Reply {
    refused: Option<AiError>,
    events: Vec<StreamEvent>,
    ending: Ending,
}

#[derive(Debug, Clone)]
enum Ending {
    /// A stop event; `None` picks `tool_use` or `end` from the events.
    Stop(Option<StopReason>),
    Cut,
    Error(AiError),
    Hang,
}

impl Reply {
    /// An empty reply that stops normally. Add events with the methods below.
    pub fn new() -> Reply {
        Reply {
            refused: None,
            events: Vec::new(),
            ending: Ending::Stop(None),
        }
    }

    /// The call fails before any response starts, as an error status or a
    /// refused connection does.
    pub fn failure(error: AiError) -> Reply {
        Reply {
            refused: Some(error),
            ..Reply::new()
        }
    }

    pub fn text(self, text: impl Into<String>) -> Reply {
        self.event(StreamEvent::Text(text.into()))
    }

    pub fn reasoning(self, text: impl Into<String>) -> Reply {
        self.event(StreamEvent::Reasoning(text.into()))
    }

    /// A complete tool call, delivered in one event.
    pub fn tool_call(
        self,
        id: impl Into<String>,
        name: impl Into<String>,
        arguments: impl Into<String>,
    ) -> Reply {
        let index = self
            .events
            .iter()
            .filter(|event| matches!(event, StreamEvent::ToolCall(_)))
            .count();
        let call = ToolCall::new(id, name, arguments);
        self.event(StreamEvent::ToolCall(ToolCallDelta::whole(index, &call)))
    }

    pub fn usage(self, usage: Usage) -> Reply {
        self.event(StreamEvent::Usage(usage))
    }

    /// Any event, for what the other methods do not cover: argument
    /// fragments, provider state, server-side tools.
    pub fn event(mut self, event: StreamEvent) -> Reply {
        self.events.push(event);
        self
    }

    /// Ends with this stop reason instead of the one the events imply.
    pub fn stops_with(mut self, reason: StopReason) -> Reply {
        self.ending = Ending::Stop(Some(reason));
        self
    }

    /// The stream ends after its events without a stop event, as when the
    /// connection is lost.
    pub fn cut_off(mut self) -> Reply {
        self.ending = Ending::Cut;
        self
    }

    /// The stream fails after its events.
    pub fn fails_with(mut self, error: AiError) -> Reply {
        self.ending = Ending::Error(error);
        self
    }

    /// After its events the stream stays open and silent: the point at
    /// which a test cancels, or lets a timeout fire. Cancelling the call's
    /// token ends the stream with [`AiError::Cancelled`], as a real provider
    /// does, and is counted in [`FakeProvider::cancellations`].
    pub fn hangs(mut self) -> Reply {
        self.ending = Ending::Hang;
        self
    }

    fn into_stream(
        self,
        cancel: CancellationToken,
        script: Arc<Mutex<Script>>,
    ) -> Result<EventStream, AiError> {
        if let Some(error) = self.refused {
            return Err(error);
        }
        let calls_tools = self
            .events
            .iter()
            .any(|event| matches!(event, StreamEvent::ToolCall(_)));
        let mut items: Vec<Result<StreamEvent, AiError>> =
            self.events.into_iter().map(Ok).collect();
        match self.ending {
            Ending::Stop(reason) => {
                let implied = if calls_tools {
                    StopReason::ToolUse
                } else {
                    StopReason::End
                };
                items.push(Ok(StreamEvent::stop(reason.unwrap_or(implied))));
            }
            Ending::Error(error) => items.push(Err(error)),
            Ending::Cut => {}
            Ending::Hang => {
                let cancelled = stream::once(async move {
                    cancel.cancelled().await;
                    lock(&script).cancellations += 1;
                    Err(AiError::Cancelled)
                });
                return Ok(stream::iter(items).chain(cancelled).boxed());
            }
        }
        Ok(stream::iter(items).boxed())
    }
}

impl Default for Reply {
    fn default() -> Reply {
        Reply::new()
    }
}

/// Clones share one script, so a test keeps a handle to the provider it gave
/// away.
#[derive(Debug, Clone)]
pub struct FakeProvider {
    kind: ProviderKind,
    runs_own_tools: bool,
    script: Arc<Mutex<Script>>,
}

#[derive(Debug)]
struct Script {
    replies: VecDeque<Reply>,
    requests: Vec<ChatRequest>,
    cancellations: usize,
    models: Result<Vec<String>, AiError>,
}

fn lock(script: &Mutex<Script>) -> MutexGuard<'_, Script> {
    // A test that panicked while holding the lock has already failed; the
    // script itself is still coherent.
    script.lock().unwrap_or_else(PoisonError::into_inner)
}

impl FakeProvider {
    /// A provider that says it is `openai` and has nothing scripted.
    pub fn new() -> FakeProvider {
        FakeProvider {
            kind: ProviderKind::OpenAi,
            runs_own_tools: false,
            script: Arc::new(Mutex::new(Script {
                replies: VecDeque::new(),
                requests: Vec::new(),
                cancellations: 0,
                models: Ok(Vec::new()),
            })),
        }
    }

    pub fn with_kind(mut self, kind: ProviderKind) -> FakeProvider {
        self.kind = kind;
        self
    }

    /// Behaves like a service that runs tools itself.
    pub fn with_own_tools(mut self) -> FakeProvider {
        self.runs_own_tools = true;
        self
    }

    pub fn with_models<I, S>(self, models: I) -> FakeProvider
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.script().models = Ok(models.into_iter().map(Into::into).collect());
        self
    }

    pub fn with_models_error(self, error: AiError) -> FakeProvider {
        self.script().models = Err(error);
        self
    }

    /// Queues the answer to the next unanswered model call.
    pub fn reply(&self, reply: Reply) {
        self.script().replies.push_back(reply);
    }

    /// Every request received so far, oldest first.
    pub fn requests(&self) -> Vec<ChatRequest> {
        self.script().requests.clone()
    }

    /// How many queued replies no call has taken yet.
    pub fn unused_replies(&self) -> usize {
        self.script().replies.len()
    }

    /// How many calls saw their token cancelled: a call that was started
    /// with a cancelled token, or a hanging reply that was cancelled.
    pub fn cancellations(&self) -> usize {
        self.script().cancellations
    }

    fn script(&self) -> MutexGuard<'_, Script> {
        lock(&self.script)
    }
}

impl Default for FakeProvider {
    fn default() -> FakeProvider {
        FakeProvider::new()
    }
}

#[async_trait]
impl Provider for FakeProvider {
    fn kind(&self) -> ProviderKind {
        self.kind
    }

    async fn stream(
        &self,
        request: &ChatRequest,
        cancel: CancellationToken,
    ) -> Result<EventStream, AiError> {
        let (reply, call_number) = {
            let mut script = self.script();
            script.requests.push(request.clone());
            if cancel.is_cancelled() {
                script.cancellations += 1;
                return Err(AiError::Cancelled);
            }
            (script.replies.pop_front(), script.requests.len())
        };
        match reply {
            Some(reply) => reply.into_stream(cancel, Arc::clone(&self.script)),
            None => Err(AiError::decode(
                "the fake provider's script",
                format!("no reply queued for model call {call_number}"),
            )),
        }
    }

    async fn list_models(&self) -> Result<Vec<String>, AiError> {
        self.script().models.clone()
    }

    fn runs_own_tools(&self) -> bool {
        self.runs_own_tools
    }
}
