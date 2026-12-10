//! Talking to models: the message model every crate above shares, the
//! provider seam, and what is needed on both sides of it.
//!
//! A conversation is a list of [`Message`]s. A [`Provider`] turns a
//! [`ChatRequest`] into a stream of [`StreamEvent`]s, and a [`TurnBuilder`]
//! folds those into the assistant's [`Turn`]. Nothing outside this crate
//! knows a provider's wire format.
//!
//! Callers do not hold a provider. [`connect`] builds the one the settings
//! name inside a [`Client`], which is what every command talks to.

pub mod anthropic;
pub mod assist;
pub mod client;
mod connect;
pub mod error;
#[cfg(any(test, feature = "test-util"))]
pub mod fake;
pub mod gemini;
pub mod json;
pub mod media;
pub mod openai;
pub mod openclaw;
pub mod provider;
pub mod realtime;
pub mod sse;
pub mod turn;
pub mod types;
mod websocket;

pub use gpterminal_core::settings::{Effort, ProviderKind};

pub use client::{Client, ClientEvent, ClientStream, RetryNotice};
pub use connect::{connect, sends_temperature};
pub use error::{AiError, ApiError, TimeoutStage};
pub use media::{Media, MediaError};
pub use provider::{EventStream, Provider, StreamEvent, ToolCallDelta};
pub use realtime::Realtime;
pub use turn::{Turn, TurnBuilder};
pub use types::{
    ChatRequest, Content, Image, ImageSource, Message, MessageRole, Part, ProviderState,
    StopReason, ToolCall, ToolDef, Usage,
};
