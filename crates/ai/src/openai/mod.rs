//! OpenAI, and every server that speaks its protocol.
//!
//! One provider, two wire formats. OpenAI's own endpoint is spoken to over
//! the Responses API: its current models call tools only there, and only
//! there do they return the reasoning items and summaries a conversation
//! replays. Every other base URL (Ollama, LM Studio, a gateway) gets Chat
//! Completions, the format those servers implement. The `openai_api`
//! setting overrides the choice.
//!
//! Requests to OpenAI's endpoint are shaped per model family (the `models`
//! module): which effort values exist, whether `temperature` is accepted,
//! how much room hidden reasoning needs under the output cap. A compatible
//! server's model is unknown, so it is sent what the user configured, unless
//! its id is that of an OpenAI reasoning model served through a gateway.

mod chat;
mod models;
mod responses;

pub(crate) use models::takes_temperature;
pub(crate) mod wire;

#[cfg(test)]
mod tests;

use std::sync::atomic::AtomicBool;

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::{StreamExt, future, stream};
use gpterminal_core::settings::{self, OpenAiApi, ProviderKind, Secret, Settings};
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::error::AiError;
use crate::provider::{EventStream, Provider};
use crate::types::ChatRequest;

pub struct OpenAi {
    http: reqwest::Client,
    /// Without a trailing slash, version segment included (`.../v1`).
    base_url: String,
    api_key: Option<Secret>,
    api: Api,
    /// The endpoint is OpenAI's own, whose models the `models` module knows.
    vendor: bool,
    /// The API refused to write reasoning summaries for this account (they
    /// need a verified organisation), so no later request asks for them.
    summaries_refused: AtomicBool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Api {
    Responses,
    Chat,
}

impl OpenAi {
    /// A key is required for OpenAI's own endpoint only: a local server
    /// takes requests without one.
    pub fn from_settings(settings: &Settings, http: reqwest::Client) -> Result<OpenAi, AiError> {
        let vendor = settings.uses_vendor_endpoint(ProviderKind::OpenAi);
        let api_key = settings.api_key().cloned();
        if vendor && api_key.is_none() {
            return Err(AiError::missing_credential(ProviderKind::OpenAi));
        }
        let api = match settings.openai_api() {
            OpenAiApi::Responses => Api::Responses,
            OpenAiApi::Chat => Api::Chat,
            OpenAiApi::Auto if vendor => Api::Responses,
            OpenAiApi::Auto => Api::Chat,
        };
        Ok(OpenAi {
            http,
            base_url: settings
                .base_url(ProviderKind::OpenAi)
                .unwrap_or_else(|| settings::OPENAI_BASE_URL.to_owned()),
            api_key,
            api,
            vendor,
            summaries_refused: AtomicBool::new(false),
        })
    }

    /// Sends a streaming request and returns the response whatever its
    /// status, or [`AiError::Cancelled`] when `cancel` fires first.
    async fn post(
        &self,
        path: &str,
        body: &impl Serialize,
        cancel: &CancellationToken,
    ) -> Result<reqwest::Response, AiError> {
        let request = self
            .http
            .post(format!("{}/{path}", self.base_url))
            .header(ACCEPT, "text/event-stream")
            .json(body);
        let request = wire::authorized(request, self.api_key.as_ref());
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(AiError::Cancelled),
            response = request.send() => Ok(response?),
        }
    }
}

#[async_trait]
impl Provider for OpenAi {
    fn kind(&self) -> ProviderKind {
        ProviderKind::OpenAi
    }

    async fn stream(
        &self,
        request: &ChatRequest,
        cancel: CancellationToken,
    ) -> Result<EventStream, AiError> {
        match self.api {
            Api::Responses => self.stream_responses(request, cancel).await,
            Api::Chat => self.stream_chat(request, cancel).await,
        }
    }

    /// Every id the endpoint lists, in ascending byte order. The list is not
    /// filtered: the API does not say which of its models can chat, and a
    /// guess by name would hide models from servers this code has never
    /// seen.
    async fn list_models(&self) -> Result<Vec<String>, AiError> {
        #[derive(Deserialize)]
        struct ModelList {
            data: Vec<Model>,
        }
        #[derive(Deserialize)]
        struct Model {
            id: String,
        }

        let request = self.http.get(format!("{}/models", self.base_url));
        let mut response = wire::authorized(request, self.api_key.as_ref())
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(wire::rejection(response).await.error.into());
        }
        let (body, whole) = wire::body_within(&mut response, MAX_DOCUMENT_BYTES).await?;
        if !whole {
            return Err(AiError::decode(
                "the openai model list",
                "it is larger than 16 MiB",
            ));
        }
        let list: ModelList = serde_json::from_slice(&body)
            .map_err(|error| AiError::decode("the openai model list", error))?;
        let mut ids: Vec<String> = list.data.into_iter().map(|model| model.id).collect();
        ids.sort_unstable();
        ids.dedup();
        Ok(ids)
    }
}

/// The most that is read of an answer that comes as one JSON document. An
/// aggregator's model list with every description is about a megabyte.
const MAX_DOCUMENT_BYTES: usize = 16 * 1024 * 1024;

/// Reads the error answer to a streaming request. A server can stall in the
/// middle of an error body like anywhere else, so the read ends when `cancel`
/// fires.
async fn rejection(
    response: reqwest::Response,
    cancel: &CancellationToken,
) -> Result<wire::Rejection, AiError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(AiError::Cancelled),
        rejection = wire::rejection(response) => Ok(rejection),
    }
}

/// The body of a successful answer to a streaming request, once it is known
/// to be a stream.
///
/// A server that ignores `stream: true` answers with one JSON document, in
/// which no event would ever be found. An answer that is not labelled an
/// event stream is therefore looked at first: a body that opens with `{` is
/// such a document, and is reported as the error it holds or as the wrong
/// kind of answer. Anything else is decoded as events whatever its label,
/// which not every server sets.
async fn event_bytes(
    mut response: reqwest::Response,
    cancel: &CancellationToken,
) -> Result<wire::ByteStream, AiError> {
    let labelled = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.trim_start().starts_with("text/event-stream"));
    if labelled {
        return Ok(response.bytes_stream().boxed());
    }
    let opening = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(AiError::Cancelled),
        opening = Opening::of(&mut response) => opening?,
    };
    let document = match opening {
        Opening::Events(first) => {
            let first = stream::once(future::ready(Ok(first)));
            return Ok(first.chain(response.bytes_stream()).boxed());
        }
        Opening::Document(document) => document,
    };
    let error = serde_json::from_slice::<Value>(&document)
        .ok()
        .and_then(|document| document.get("error").cloned())
        .filter(|error| !error.is_null());
    Err(match error {
        Some(error) => wire::stream_error(&error),
        None => AiError::decode(
            "the openai response",
            "the server sent one JSON document where an event stream was asked for",
        ),
    })
}

/// How an answer without the label of an event stream begins.
enum Opening {
    /// With the first bytes of what is taken for events.
    Events(Bytes),
    /// With `{`: the whole of the JSON document, as far as it is read.
    Document(Vec<u8>),
}

impl Opening {
    async fn of(response: &mut reqwest::Response) -> Result<Opening, reqwest::Error> {
        let first = response.chunk().await?.unwrap_or_default();
        if !first.trim_ascii_start().starts_with(b"{") {
            return Ok(Opening::Events(first));
        }
        let (rest, _) = wire::body_within(response, MAX_DOCUMENT_BYTES).await?;
        Ok(Opening::Document([&first[..], &rest[..]].concat()))
    }
}

/// The API rejects JSON mode unless the word "JSON" occurs somewhere in the
/// conversation. A caller that asks for JSON says so in its prompt; one that
/// did not is better served by an answer read leniently than by a 400.
fn asks_for_json(request: &ChatRequest) -> bool {
    request.json
        && request
            .messages
            .iter()
            .any(|message| message.text().to_ascii_lowercase().contains("json"))
}
