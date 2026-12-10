//! The seam between the conversation code and a model service.

use std::pin::Pin;

use async_trait::async_trait;
use futures_util::Stream;
use gpterminal_core::settings::ProviderKind;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::error::AiError;
use crate::types::{ChatRequest, StopReason, ToolCall, Usage};

/// The events of one response, in arrival order. The stream ends when the
/// response does. Dropping it abandons the request without a word to the
/// service; cancelling the token given to [`Provider::stream`] is the way
/// that lets a provider finish its protocol first.
pub type EventStream = Pin<Box<dyn Stream<Item = Result<StreamEvent, AiError>> + Send>>;

/// A model service.
#[async_trait]
pub trait Provider: Send + Sync {
    fn kind(&self) -> ProviderKind;

    /// Starts one model call.
    ///
    /// # Failures and retries
    ///
    /// A failure comes out in one of two places: as the `Err` of this call
    /// when nothing of a response was received (no connection, an error
    /// status), or as an `Err` item of the stream, which ends with it.
    ///
    /// The client may send the request again when the failure
    /// [is retryable](AiError::is_retryable) and no event of the response
    /// has been delivered: this call returned `Err`, or the first item of
    /// the stream is an `Err`. That covers an error status, a connection
    /// lost after the response headers, and an error the service sends as
    /// its first event after a 200 (Anthropic's `overloaded_error`). After
    /// the first delivered event there is no retry. This is the only place
    /// the rule is stated.
    ///
    /// A provider therefore emits nothing before the first piece of the
    /// model's response has arrived: no `Usage`, no `ProviderState`, no
    /// event made up to show progress. Any event ends the retry window.
    ///
    /// # Cancellation
    ///
    /// When `cancel` is cancelled the provider stops: it tells the service
    /// where the protocol has a way to (OpenClaw sends `chat.abort`, so the
    /// remote agent stops running tools), closes the connection, and ends
    /// the stream with `Err(AiError::Cancelled)`. A call that has not
    /// returned yet returns that error. The caller keeps polling the stream
    /// until it ends; that is what gives the provider the time to do this.
    ///
    /// # The end of a response
    ///
    /// A response that ended the way the provider intended carries exactly
    /// one [`StreamEvent::Stop`]. A stream that ends without one was cut off.
    async fn stream(
        &self,
        request: &ChatRequest,
        cancel: CancellationToken,
    ) -> Result<EventStream, AiError>;

    /// The ids of the models this provider can chat with.
    async fn list_models(&self) -> Result<Vec<String>, AiError>;

    /// True when the service runs tools itself (OpenClaw). The caller then
    /// offers no tools, runs no tool loop, and gets the service's own tool
    /// activity as [`StreamEvent::ServerToolStart`] and
    /// [`StreamEvent::ServerToolResult`].
    fn runs_own_tools(&self) -> bool {
        false
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    /// More of the visible answer.
    Text(String),
    /// More of the model's reasoning, or of the provider's summary of it.
    /// Shown to the user, never sent back as text.
    Reasoning(String),
    /// Part of a tool call. See [`ToolCallDelta`].
    ToolCall(ToolCallDelta),
    /// The service started a tool of its own. For display only.
    ServerToolStart {
        /// Pairs the start with its result when the service names its calls.
        id: Option<String>,
        name: String,
        /// The arguments as the service sent them, JSON text or empty.
        arguments: String,
    },
    /// A tool of the service finished. For display only.
    ServerToolResult {
        id: Option<String>,
        name: String,
        /// The result as the service sent it: JSON text, or plain text when
        /// the result was a JSON string.
        result: String,
    },
    /// What the provider wants back on the next request (see
    /// [`crate::types::ProviderState`]). Each event replaces the one before.
    /// A provider sends it once the data is valid to replay beside the text
    /// and tool calls already emitted, because a turn that is cancelled
    /// afterwards is stored with it.
    ProviderState(Value),
    /// Running totals for this response; later events are merged with
    /// [`Usage::merge`].
    Usage(Usage),
    /// The model stopped. `detail` is the provider's own word for the reason
    /// or its explanation of a refusal, for display.
    Stop {
        reason: StopReason,
        detail: Option<String>,
    },
}

impl StreamEvent {
    pub fn stop(reason: StopReason) -> StreamEvent {
        StreamEvent::Stop {
            reason,
            detail: None,
        }
    }
}

/// A fragment of a tool call, as streaming APIs deliver them: the id and name
/// once, the argument text in pieces.
///
/// `index` says which call of the response a fragment belongs to, when the
/// API says so. Without one, a fragment continues the call before it unless
/// it brings a new id. A provider that delivers calls whole (Gemini) gives
/// each its own index, so calls that lack ids are still kept apart.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolCallDelta {
    pub index: Option<usize>,
    pub id: Option<String>,
    pub name: Option<String>,
    /// The next piece of the JSON argument text; may be empty.
    pub arguments: String,
}

impl ToolCallDelta {
    /// A call delivered in one piece, as the `index`-th call of the response.
    pub fn whole(index: usize, call: &ToolCall) -> ToolCallDelta {
        ToolCallDelta {
            index: Some(index),
            id: Some(call.id.clone()).filter(|id| !id.is_empty()),
            name: Some(call.name.clone()),
            arguments: call.arguments.clone(),
        }
    }
}
