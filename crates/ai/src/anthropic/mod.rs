//! Claude, through Anthropic's Messages API or a gateway that speaks it.
//!
//! Every call is streamed, also the ones a command wants whole: a long
//! answer outlasts the time an unstreamed request is given, and a stream is
//! what tells a slow answer from a dead connection.

use std::collections::BTreeSet;
use std::time::Duration;

use async_trait::async_trait;
use gpterminal_core::settings::{self, ProviderKind, Settings};
use reqwest::Url;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue, LOCATION};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::error::AiError;
use crate::provider::{EventStream, Provider};
use crate::types::ChatRequest;

mod error;
mod model;
mod ordered;
mod request;
mod state;
mod stream;

#[cfg(test)]
mod tests;

/// The API version this module is written against. It decides what a
/// request may contain: from this version on, sampling parameters are
/// rejected on every model.
const API_VERSION: &str = "2026-10-21";

const EVENT_STREAM: &str = "text/event-stream";

/// The most models one page of the listing returns.
const MODELS_PAGE_SIZE: &str = "1000";

/// The most pages of the listing that are read. That many full pages are
/// more models than any service has; one that still reports more is not
/// paging.
const MODEL_PAGES_MAX: usize = 20;

/// The most that is read of one page of the listing.
const MODEL_PAGE_BYTES: usize = 8 * 1024 * 1024;

/// The most that is read of the body of an error response. The API's error
/// object is a few hundred bytes; a proxy's error page can be any size.
const ERROR_BODY_BYTES: usize = 64 * 1024;

/// How long the body of an error response is waited for.
const ERROR_BODY_PATIENCE: Duration = Duration::from_secs(5);

/// The Anthropic provider. Clones share the connection pool of the HTTP
/// client it was built with.
#[derive(Debug, Clone)]
pub struct Anthropic {
    http: reqwest::Client,
    /// The address the `/v1/...` paths are added to.
    root: Url,
    headers: HeaderMap,
    vendor_endpoint: bool,
}

impl Anthropic {
    /// The provider as `settings` configure it: the endpoint of
    /// [`Settings::base_url`], the API key as `x-api-key` and the token of
    /// `ANTHROPIC_AUTH_TOKEN` as a bearer token, both when both are set.
    /// Anthropic itself needs one of the two; a gateway may need neither.
    pub fn from_settings(settings: &Settings, http: reqwest::Client) -> Result<Anthropic, AiError> {
        let provider = ProviderKind::Anthropic;
        if !settings.is_usable(provider) {
            return Err(AiError::missing_credential(provider));
        }
        let mut headers = HeaderMap::new();
        headers.insert("anthropic-version", HeaderValue::from_static(API_VERSION));
        if let Some(key) = settings.anthropic_api_key() {
            let value = credential(key.expose(), "the Anthropic API key", "anthropic_api_key")?;
            headers.insert("x-api-key", value);
        }
        if let Some(token) = settings.anthropic_auth_token() {
            let value = credential(
                &format!("Bearer {}", token.expose()),
                "the Anthropic auth token",
                settings::ANTHROPIC_AUTH_TOKEN_VAR,
            )?;
            headers.insert(AUTHORIZATION, value);
        }
        let base_url = settings
            .base_url(provider)
            .unwrap_or_else(|| settings::ANTHROPIC_BASE_URL.to_owned());
        Ok(Anthropic {
            http,
            root: endpoint_root(&base_url)?,
            headers,
            vendor_endpoint: settings.uses_vendor_endpoint(provider),
        })
    }

    /// The address of one of the API's paths.
    fn endpoint(&self, path: &[&str]) -> Url {
        let mut url = self.root.clone();
        // An http address, which is all that settings admit, always has a
        // path that can be extended.
        if let Ok(mut segments) = url.path_segments_mut() {
            segments.pop_if_empty().extend(path);
        }
        url
    }

    /// Sends a request and returns the response if its status is a success.
    async fn exchange(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, AiError> {
        let request = request.headers(self.headers.clone()).build()?;
        let asked = request.url().clone();
        let response = self.http.execute(request).await?;
        if response.url() != &asked {
            return Err(redirected(Some(response.url())));
        }
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        if status.is_redirection() {
            let target = response
                .headers()
                .get(LOCATION)
                .and_then(|location| location.to_str().ok())
                .and_then(|location| asked.join(location).ok());
            return Err(redirected(target.as_ref()));
        }
        Err(error_of(response, ERROR_BODY_PATIENCE).await)
    }

    async fn post_messages(
        &self,
        body: &request::Body<'_>,
        cancel: &CancellationToken,
    ) -> Result<reqwest::Response, AiError> {
        let request = self
            .http
            .post(self.endpoint(&["v1", "messages"]))
            .json(body);
        let response = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(AiError::Cancelled),
            response = self.exchange(request) => response?,
        };
        // A gateway that ignores `stream` answers 200 with one JSON
        // document, which would read as a stream without events.
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or(EVENT_STREAM);
        // Media type names are not case-sensitive.
        let is_event_stream = content_type
            .get(..EVENT_STREAM.len())
            .is_some_and(|kind| kind.eq_ignore_ascii_case(EVENT_STREAM));
        if !is_event_stream {
            return Err(AiError::decode(
                "the anthropic response",
                format!("expected an event stream, got `{content_type}`"),
            ));
        }
        Ok(response)
    }

    async fn model_page(&self, url: Url) -> Result<ModelPage, AiError> {
        let mut response = match self.exchange(self.http.get(url)).await {
            // A gateway often serves the Messages path and nothing else.
            Err(AiError::Api(missing)) if missing.status == Some(404) => {
                return Err(AiError::Unsupported {
                    provider: ProviderKind::Anthropic,
                    feature: "listing models".to_owned(),
                    hint: Some(
                        "this endpoint has no model list; name the model with `gpterminal config set model <id>`"
                            .to_owned(),
                    ),
                });
            }
            response => response?,
        };
        let mut body = Vec::new();
        if !read_body(&mut response, MODEL_PAGE_BYTES, &mut body).await? {
            return Err(AiError::decode(
                "the anthropic model list",
                "a page of it is larger than 8 MiB",
            ));
        }
        serde_json::from_slice(&body)
            .map_err(|error| AiError::decode("the anthropic model list", error))
    }
}

/// The configured address as the root of the API's paths. Settings admit
/// http addresses only, but those may end in a query string or a fragment,
/// and with a path added behind one the request, and the key with it, would
/// go to a path nobody meant.
fn endpoint_root(base_url: &str) -> Result<Url, AiError> {
    match Url::parse(base_url) {
        Ok(url) if url.query().is_none() && url.fragment().is_none() => Ok(url),
        _ => Err(AiError::Config {
            provider: ProviderKind::Anthropic,
            message:
                "the Anthropic endpoint must be a plain address, without a query string or a fragment"
                    .to_owned(),
            hint: Some(
                "set anthropic_base_url to the address the API is served under; `gpterminal config list` shows where the current one comes from"
                    .to_owned(),
            ),
        }),
    }
}

/// The error for an endpoint that redirects. Whatever a redirect points at
/// would get the API key and the conversation (a gateway that sends an
/// expired session to its sign-in page is the usual case), so its answer is
/// never taken for the model's. Not following the redirect is the HTTP
/// client's part; a response that comes from another address than the one
/// asked shows a client that did follow, and is refused all the same.
fn redirected(to: Option<&Url>) -> AiError {
    let message = match to {
        Some(url) => format!(
            "the Anthropic endpoint redirects to {}{}",
            url.origin().ascii_serialization(),
            url.path()
        ),
        None => "the Anthropic endpoint answers with a redirect".to_owned(),
    };
    AiError::Config {
        provider: ProviderKind::Anthropic,
        message,
        hint: Some(
            "set anthropic_base_url to the address that serves the API itself, or sign in to the gateway again"
                .to_owned(),
        ),
    }
}

/// The error a response with an error status stands for. The status says
/// what happened even when the body is lost, late or endless, so the body is
/// read no further than an error object reaches and no longer than
/// `patience`.
async fn error_of(mut response: reqwest::Response, patience: Duration) -> AiError {
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let mut body = Vec::new();
    let _ = tokio::time::timeout(
        patience,
        read_body(&mut response, ERROR_BODY_BYTES, &mut body),
    )
    .await;
    error::from_response(status, &headers, &body)
}

/// Appends the body to `into` until it ends or `into` holds `limit` bytes,
/// and says whether it ended.
async fn read_body(
    response: &mut reqwest::Response,
    limit: usize,
    into: &mut Vec<u8>,
) -> Result<bool, reqwest::Error> {
    while let Some(chunk) = response.chunk().await? {
        let room = limit - into.len();
        into.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if chunk.len() > room {
            return Ok(false);
        }
    }
    Ok(true)
}

fn credential(value: &str, what: &str, setting: &str) -> Result<HeaderValue, AiError> {
    let mut value = HeaderValue::from_str(value).map_err(|_| AiError::Config {
        provider: ProviderKind::Anthropic,
        message: format!("{what} holds a character that cannot be sent in a header"),
        hint: Some(format!(
            "check {setting} for stray characters such as a line break"
        )),
    })?;
    value.set_sensitive(true);
    Ok(value)
}

#[derive(Debug, Deserialize)]
struct ModelPage {
    data: Vec<ModelEntry>,
    #[serde(default)]
    has_more: bool,
    #[serde(default)]
    last_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ModelEntry {
    id: String,
}

#[async_trait]
impl Provider for Anthropic {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Anthropic
    }

    async fn stream(
        &self,
        request: &ChatRequest,
        cancel: CancellationToken,
    ) -> Result<EventStream, AiError> {
        let options = request::Options {
            vendor_endpoint: self.vendor_endpoint,
            replay_thinking: true,
        };
        let body = request::build(request, options)?;
        let response = match self.post_messages(&body, &cancel).await {
            // The API checks the thinking blocks it gets back against the
            // conversation that produced them, and rejects the request when
            // an earlier turn no longer is what it was (a secret masked in
            // it since, a session continued under another account). The
            // error has no code of its own, and no retry of the same body
            // ever passes. The documented way out is to send the
            // conversation once more without any thinking block, which
            // costs the model that reasoning and nothing else. Any other
            // 400 simply fails a second time.
            Err(AiError::Api(refused))
                if refused.status == Some(400) && body.replays_thinking() =>
            {
                let without_thinking = request::build(
                    request,
                    request::Options {
                        replay_thinking: false,
                        ..options
                    },
                )?;
                self.post_messages(&without_thinking, &cancel).await?
            }
            sent => sent?,
        };
        Ok(stream::events(response, cancel))
    }

    /// Every model the key can use, sorted. All of them chat, so there is
    /// nothing to filter. A failure is an error, never a made-up list.
    async fn list_models(&self) -> Result<Vec<String>, AiError> {
        let mut ids = BTreeSet::new();
        let mut after: Option<String> = None;
        for _ in 0..MODEL_PAGES_MAX {
            let mut url = self.endpoint(&["v1", "models"]);
            url.query_pairs_mut().append_pair("limit", MODELS_PAGE_SIZE);
            if let Some(after) = &after {
                url.query_pairs_mut().append_pair("after_id", after);
            }
            let page = self.model_page(url).await?;
            let known = ids.len();
            ids.extend(
                page.data
                    .into_iter()
                    .map(|model| model.id)
                    .filter(|id| !id.is_empty()),
            );
            match page.last_id {
                // A page that brings nothing new is the same page again.
                Some(last) if page.has_more && ids.len() > known => after = Some(last),
                _ => return Ok(ids.into_iter().collect()),
            }
        }
        Err(AiError::decode(
            "the anthropic model list",
            format!("it goes on after {MODEL_PAGES_MAX} pages"),
        ))
    }
}
