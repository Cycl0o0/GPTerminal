//! Google's Gemini models, over `streamGenerateContent`.
//!
//! Every call streams, the one-shot ones included, and an answer longer than
//! one request may return is continued here, hop after hop, so the caller
//! sees a single response.

use std::collections::VecDeque;
use std::fmt;

use async_trait::async_trait;
use futures_util::stream;
use gpterminal_core::settings::{ProviderKind, Settings};
use reqwest::header::{HeaderValue, LOCATION, RETRY_AFTER};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::error::{AiError, parse_retry_after};
use crate::provider::{EventStream, Provider, StreamEvent};
use crate::sse::{SseDecoder, SseEvent};
use crate::types::ChatRequest;

mod api_error;
mod model;
mod request;
mod response;
mod state;

#[cfg(test)]
mod tests;

pub(crate) use model::takes_temperature;
use request::GenerateContentRequest;
use response::{Finish, Reader};

const PROVIDER: ProviderKind = ProviderKind::Gemini;

/// The route that carries what this module sends: `parametersJsonSchema`,
/// `thinkingLevel`, function-call ids.
const API_VERSION: &str = "v1beta";

/// A header, so the key appears in no URL and therefore in no log or error
/// that quotes one.
const KEY_HEADER: &str = "x-goog-api-key";

/// A request returns at most 65,536 output tokens and the context window
/// holds 1,048,576, so no answer has more hops than this. It bounds a server
/// that answers every hop with another continuation.
const MAX_HOPS: usize = 16;

/// Far more pages of 1,000 than the catalogue has. It bounds a server whose
/// page tokens never end.
const MAX_MODEL_PAGES: usize = 50;

/// An error object is a few hundred bytes. A gateway's error page can be
/// any size, and nothing past the first kilobytes of it is of use.
const ERROR_BODY_LIMIT: usize = 64 * 1024;

/// A page of 1,000 models is well under a megabyte. A larger body is no
/// model list, and nothing else bounds what a wrong address may send.
const MODEL_PAGE_LIMIT: usize = 4 * 1024 * 1024;

/// How many characters of a text the endpoint explains itself with are
/// passed on. The longest messages of the API itself, the quota errors that
/// list every exceeded metric, fit.
const EXPLANATION_LIMIT: usize = 1_000;

/// The Gemini API. A clone shares the connection pool; the stream of an
/// answer holds one to ask for its later hops.
#[derive(Clone)]
pub struct Gemini {
    http: reqwest::Client,
    /// The root the versioned paths are appended to.
    base: Url,
    /// `None` for a gateway or local server that needs no key.
    key: Option<HeaderValue>,
}

impl Gemini {
    /// The provider for the configured endpoint and key. Without a key it
    /// is only built for an endpoint other than Google's own.
    pub fn from_settings(settings: &Settings, http: reqwest::Client) -> Result<Gemini, AiError> {
        let key = match settings.gemini_api_key() {
            Some(key) => {
                let mut value =
                    HeaderValue::from_str(key.expose()).map_err(|_| AiError::InvalidRequest {
                        message: "the Gemini API key holds a character that cannot be sent"
                            .to_owned(),
                    })?;
                value.set_sensitive(true);
                Some(value)
            }
            None if settings.uses_vendor_endpoint(PROVIDER) => {
                return Err(AiError::missing_credential(PROVIDER));
            }
            None => None,
        };
        let base = settings
            .base_url(PROVIDER)
            .ok_or_else(|| unusable_endpoint("it is not set"))
            .and_then(|base| Url::parse(&base).map_err(unusable_endpoint))?;
        let gemini = Gemini { http, base, key };
        // Fails now, with the setting named, instead of on the first call.
        gemini.url("models")?;
        Ok(gemini)
    }

    /// `<base>/v1beta/<resource>`. The segments are escaped one by one, so
    /// nothing in a model id can reach another path or the query.
    fn url(&self, resource: &str) -> Result<Url, AiError> {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|()| unusable_endpoint("it cannot carry a path"))?
            .pop_if_empty()
            .push(API_VERSION)
            .extend(resource.split('/'));
        Ok(url)
    }

    fn stream_url(&self, model: &str) -> Result<Url, AiError> {
        // An id with a slash already names its collection (`models/...`,
        // `tunedModels/...`); a bare one is a model.
        let resource = if model.contains('/') {
            format!("{model}:streamGenerateContent")
        } else {
            format!("models/{model}:streamGenerateContent")
        };
        let mut url = self.url(&resource)?;
        url.query_pairs_mut().append_pair("alt", "sse");
        Ok(url)
    }

    /// Sends `request` and returns the response once it has started with a
    /// success status.
    async fn send(
        &self,
        mut request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, AiError> {
        if let Some(key) = &self.key {
            request = request.header(KEY_HEADER, key.clone());
        }
        let response = request.send().await?;
        let status = response.status();
        if status.is_success() {
            Ok(response)
        } else if status.is_redirection() {
            Err(redirected(&response))
        } else {
            Err(failure(response).await)
        }
    }

    /// Starts one hop of an answer.
    async fn open(
        &self,
        url: &Url,
        body: &GenerateContentRequest,
        cancel: &CancellationToken,
    ) -> Result<Events, AiError> {
        let response = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(AiError::Cancelled),
            response = self.send(self.http.post(url.clone()).json(body)) => response?,
        };
        Ok(Events::new(response))
    }
}

#[async_trait]
impl Provider for Gemini {
    fn kind(&self) -> ProviderKind {
        PROVIDER
    }

    async fn stream(
        &self,
        request: &ChatRequest,
        cancel: CancellationToken,
    ) -> Result<EventStream, AiError> {
        let body = request::build(request)?;
        let url = self.stream_url(&request.model)?;
        let events = self.open(&url, &body, &cancel).await?;
        let answer = Answer {
            gemini: self.clone(),
            url,
            body,
            cancel,
            events,
            continuation: None,
            reader: Reader::default(),
            hops: 1,
            ready: VecDeque::new(),
            ended: false,
        };
        Ok(Box::pin(stream::unfold(answer, Answer::next)))
    }

    async fn list_models(&self) -> Result<Vec<String>, AiError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Page {
            #[serde(default)]
            models: Vec<Listed>,
            #[serde(default)]
            next_page_token: Option<String>,
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Listed {
            name: String,
            #[serde(default)]
            supported_generation_methods: Vec<String>,
        }

        let mut ids = Vec::new();
        let mut page_token: Option<String> = None;
        for _ in 0..MAX_MODEL_PAGES {
            let mut url = self.url("models")?;
            url.query_pairs_mut().append_pair("pageSize", "1000");
            if let Some(token) = &page_token {
                url.query_pairs_mut().append_pair("pageToken", token);
            }
            let body = page_body(self.send(self.http.get(url)).await?).await?;
            let page: Page = serde_json::from_slice(&body).map_err(unreadable_list)?;
            // The list also holds embedding and other models that cannot
            // answer a chat.
            ids.extend(
                page.models
                    .into_iter()
                    .filter(|model| {
                        model
                            .supported_generation_methods
                            .iter()
                            .any(|method| method == "generateContent")
                    })
                    .map(|model| match model.name.strip_prefix("models/") {
                        Some(id) => id.to_owned(),
                        None => model.name,
                    }),
            );
            page_token = page.next_page_token.filter(|token| !token.is_empty());
            if page_token.is_none() {
                // An account always has models. A list without any means
                // the endpoint answered in some other format, and showing
                // nothing would hide that.
                if ids.is_empty() {
                    return Err(unreadable_list("it names no model that generates content"));
                }
                ids.sort();
                ids.dedup();
                return Ok(ids);
            }
        }
        Err(unreadable_list("it does not end"))
    }
}

/// The events of one response body.
struct Events {
    response: reqwest::Response,
    decoder: SseDecoder,
    ready: VecDeque<SseEvent>,
    seen_any: bool,
    ended: bool,
}

impl Events {
    fn new(response: reqwest::Response) -> Events {
        Events {
            response,
            decoder: SseDecoder::new(),
            ready: VecDeque::new(),
            seen_any: false,
            ended: false,
        }
    }

    /// The next event, or `None` once the body has ended.
    async fn next(&mut self) -> Result<Option<SseEvent>, AiError> {
        loop {
            if let Some(event) = self.ready.pop_front() {
                return Ok(Some(event));
            }
            if self.ended {
                return Ok(None);
            }
            let events = match self.response.chunk().await? {
                Some(bytes) => match self.decoder.feed(&bytes) {
                    Ok(events) => events,
                    Err(too_long) => {
                        self.ended = true;
                        return Err(AiError::decode("the gemini stream", too_long));
                    }
                },
                None => {
                    self.ended = true;
                    Vec::from_iter(self.decoder.finish())
                }
            };
            self.seen_any |= !events.is_empty();
            // A success status over a body without a single event is not
            // this API: an HTML page, a JSON document, nothing at all. An
            // empty answer would hide that the address is wrong.
            if self.ended && !self.seen_any {
                return Err(not_the_api(
                    self.response.url(),
                    "the response held no event",
                ));
            }
            self.ready.extend(events);
        }
    }
}

/// One answer being read: the events of the current hop, and what is needed
/// to ask for the next one.
struct Answer {
    gemini: Gemini,
    url: Url,
    body: GenerateContentRequest,
    cancel: CancellationToken,
    events: Events,
    /// The token of a hop that ended asking to be continued, until the next
    /// hop is opened with it.
    continuation: Option<String>,
    reader: Reader,
    hops: usize,
    ready: VecDeque<Result<StreamEvent, AiError>>,
    ended: bool,
}

impl Answer {
    async fn next(mut self) -> Option<(Result<StreamEvent, AiError>, Answer)> {
        loop {
            if let Some(item) = self.ready.pop_front() {
                return Some((item, self));
            }
            if self.ended {
                return None;
            }
            if let Err(error) = self.advance().await {
                // A turn that fails or is cancelled is recorded with what
                // it had used.
                self.ready.extend(self.reader.unreported_usage().map(Ok));
                self.ready.push_back(Err(error));
                self.ended = true;
            }
        }
    }

    /// Opens the hop that is due, or else reads one chunk and queues its
    /// events.
    async fn advance(&mut self) -> Result<(), AiError> {
        // The next hop is asked for here, a call after the one that read
        // the last chunk of the hop before: what that chunk brought is
        // delivered first and does not wait for another request to answer.
        if let Some(token) = self.continuation.take() {
            self.body.continuation_token = Some(token);
            self.events = self
                .gemini
                .open(&self.url, &self.body, &self.cancel)
                .await?;
            self.hops += 1;
            return Ok(());
        }
        let event = tokio::select! {
            biased;
            () = self.cancel.cancelled() => return Err(AiError::Cancelled),
            event = self.events.next() => event?,
        };
        let Some(event) = event else {
            // Closed before any finish reason: the answer was cut off, and
            // the missing stop event says so. What it used still counts.
            self.ready.extend(self.reader.unreported_usage().map(Ok));
            self.ended = true;
            return Ok(());
        };
        let mut events = Vec::new();
        let finish = self.reader.read(&event.data, &mut events)?;
        self.ready.extend(events.into_iter().map(Ok));
        match finish {
            None => {}
            Some(Finish::Continue(token)) if self.hops < MAX_HOPS => {
                self.reader.start_hop();
                self.continuation = Some(token);
            }
            // The chunk with the finish reason is the last of its request;
            // nothing after it is waited for.
            Some(finish) => {
                self.ready.push_back(Ok(finish.into_stop()));
                self.ended = true;
            }
        }
        Ok(())
    }
}

async fn failure(response: reqwest::Response) -> AiError {
    let status = response.status().as_u16();
    let retry_after = response
        .headers()
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(parse_retry_after);
    let body = error_body(response).await;
    api_error::from_response(status, retry_after, &body).into()
}

/// As much of an error body as is worth reading. A body that cannot be read
/// leaves the status, which is what the error is classified by.
async fn error_body(mut response: reqwest::Response) -> String {
    let mut body = Vec::new();
    while body.len() < ERROR_BODY_LIMIT
        && let Ok(Some(chunk)) = response.chunk().await
    {
        body.extend_from_slice(&chunk);
    }
    String::from_utf8_lossy(&body).into_owned()
}

/// The body of one page of the model list.
async fn page_body(mut response: reqwest::Response) -> Result<Vec<u8>, AiError> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > MODEL_PAGE_LIMIT {
            return Err(unreadable_list("it is larger than a list of models can be"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn unreadable_list(detail: impl fmt::Display) -> AiError {
    // A parser's complaint quotes the value it stumbled over, however long.
    AiError::decode("the gemini model list", printable(&detail.to_string()))
}

/// Text the endpoint sent to explain itself, or text that quotes what it
/// sent, as it may be shown. It ends up on a terminal and comes from
/// whatever host the base URL names, so the control characters an escape
/// sequence is made of become spaces and only the beginning of a long text
/// is kept.
fn printable(text: &str) -> String {
    let mut chars = text.chars();
    let mut shown: String = chars
        .by_ref()
        .take(EXPLANATION_LIMIT)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if chars.next().is_some() {
        shown.push_str("...");
    }
    shown
}

/// The API never redirects. An address that does is a gateway's sign-in
/// page, a captive portal or a host that has moved.
fn redirected(response: &reqwest::Response) -> AiError {
    let target = response
        .headers()
        .get(LOCATION)
        .and_then(|location| location.to_str().ok())
        .and_then(|location| response.url().join(location).ok())
        .filter(|target| target.origin().is_tuple());
    let detail = match target {
        // Without the query, where a sign-in redirect carries its tokens.
        Some(target) => format!(
            "it redirects to {}{}",
            target.origin().ascii_serialization(),
            target.path()
        ),
        None => format!("it answered with status {}", response.status().as_u16()),
    };
    not_the_api(response.url(), printable(&detail))
}

fn unusable_endpoint(detail: impl fmt::Display) -> AiError {
    AiError::Config {
        provider: PROVIDER,
        message: format!("gemini_base_url is not a usable address: {detail}"),
        hint: Some(
            "set it with `gpterminal config set gemini_base_url <url>`, or unset it to use Google's endpoint"
                .to_owned(),
        ),
    }
}

/// The address answers, but not as this API does.
fn not_the_api(endpoint: &Url, detail: impl fmt::Display) -> AiError {
    AiError::Config {
        provider: PROVIDER,
        message: format!(
            "{} does not answer as the Gemini API: {detail}",
            endpoint.origin().ascii_serialization()
        ),
        hint: Some(
            "set the API's address with `gpterminal config set gemini_base_url <url>`, or unset it to use Google's endpoint"
                .to_owned(),
        ),
    }
}
