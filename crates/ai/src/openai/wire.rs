//! What both OpenAI wire formats and the media endpoints share: the
//! credential header, the error format, and the loop that turns a
//! server-sent-event response into stream events.

use std::collections::VecDeque;
use std::pin::Pin;

use bytes::Bytes;
use futures_util::{Stream, StreamExt, stream};
use gpterminal_core::settings::{ProviderKind, Secret};
use reqwest::header::{HeaderMap, RETRY_AFTER};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::error::{AiError, ApiError, parse_retry_after};
use crate::provider::{EventStream, StreamEvent};
use crate::sse::{self, SseEvent};

/// The `error.code` (or `error.type`) values of a 429 that no wait cures:
/// the account has no credit left or has reached a spending limit.
const EXHAUSTED: [&str; 6] = [
    "insufficient_quota",
    "credit_balance_exhausted",
    "organization_spend_limit_exceeded",
    "project_spend_limit_exceeded",
    "api_key_spend_limit_exceeded",
    "organization_usage_limit_exceeded",
];

/// How much of an error answer is read. The API's own are a few hundred
/// bytes, and a megabyte also holds the complaint of a server that quotes
/// the request back; what comes after that is left on the wire.
const MAX_ERROR_BYTES: usize = 1024 * 1024;

/// Reads the body of `response` as far as `limit` bytes. The flag is false
/// when the body went on beyond that: the rest is not read, so the server
/// does not decide how much memory an answer takes.
pub(crate) async fn body_within(
    response: &mut reqwest::Response,
    limit: usize,
) -> Result<(Vec<u8>, bool), reqwest::Error> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        let room = limit - body.len();
        if chunk.len() > room {
            body.extend_from_slice(&chunk[..room]);
            return Ok((body, false));
        }
        body.extend_from_slice(&chunk);
    }
    Ok((body, true))
}

/// Adds the bearer credential. A local server needs none, and then no
/// `Authorization` header is sent at all.
pub(crate) fn authorized(
    request: reqwest::RequestBuilder,
    api_key: Option<&Secret>,
) -> reqwest::RequestBuilder {
    match api_key {
        Some(key) => request.bearer_auth(key.expose()),
        None => request,
    }
}

/// An error answer of the API.
pub(crate) struct Rejection {
    pub error: ApiError,
    /// The request field the API blames, from `error.param`.
    pub param: Option<String>,
}

/// Reads an error response. A body that is not in OpenAI's error format (a
/// proxy's HTML page), or that cannot be read to its end, leaves the message
/// empty; the status still classifies the failure.
pub(crate) async fn rejection(mut response: reqwest::Response) -> Rejection {
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let (body, _) = body_within(&mut response, MAX_ERROR_BYTES)
        .await
        .unwrap_or_default();
    let described = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|body| body.get("error").map(Described::read))
        .unwrap_or_default();

    let mut error = ApiError::new(ProviderKind::OpenAi, status, described.message)
        .with_retry_after(header(&headers, RETRY_AFTER.as_str()).and_then(parse_retry_after));
    let names = [described.code.as_deref(), described.kind.as_deref()];
    let exhausted = status == 429 && names.iter().flatten().any(|name| EXHAUSTED.contains(name));
    if exhausted || header(&headers, "x-should-retry") == Some("false") {
        error = error.permanent();
    }
    if let Some(name) = described.code.or(described.kind) {
        error = error.with_code(name);
    }
    Rejection {
        error,
        param: described.param,
    }
}

/// An error the API sent inside a stream that had started with 200: the
/// `error` member of a chunk, of an `error` event or of a failed response.
///
/// It has no HTTP status. Where its code is one the API documents with a
/// status, it gets that status, so a failure that opens the stream is
/// retried like the same failure sent as a status.
pub(super) fn stream_error(error: &Value) -> AiError {
    let described = Described::read(error);
    let mut api = ApiError::in_stream(ProviderKind::OpenAi, described.message);
    let names = [described.code.as_deref(), described.kind.as_deref()];
    for name in names.into_iter().flatten() {
        let status = match name {
            "rate_limit_exceeded" | "rate_limit_error" | "slow_down" => 429,
            "server_error" => 500,
            "server_is_overloaded" | "service_unavailable_error" => 503,
            name if EXHAUSTED.contains(&name) => {
                api = api.permanent();
                429
            }
            _ => continue,
        };
        api = api.with_status(status);
        break;
    }
    if let Some(name) = described.code.or(described.kind) {
        api = api.with_code(name);
    }
    api.into()
}

/// The members of an `error` object the docs name.
#[derive(Default)]
struct Described {
    message: String,
    kind: Option<String>,
    code: Option<String>,
    param: Option<String>,
}

impl Described {
    fn read(error: &Value) -> Described {
        // Some compatible servers send the message alone, as a string.
        if let Some(message) = error.as_str() {
            return Described {
                message: message.to_owned(),
                ..Described::default()
            };
        }
        let text = |name: &str| match error.get(name) {
            Some(Value::String(text)) if !text.is_empty() => Some(text.clone()),
            // Not every server keeps `code` a string.
            Some(Value::Number(number)) => Some(number.to_string()),
            _ => None,
        };
        Described {
            message: text("message").unwrap_or_default(),
            kind: text("type"),
            code: text("code"),
            param: text("param"),
        }
    }
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok()
}

/// Reads the server-sent events of one wire format.
pub(super) trait Decode: Send + 'static {
    /// Takes the next event and appends what it means to `out`.
    fn event(&mut self, event: SseEvent, out: &mut Vec<Result<StreamEvent, AiError>>) -> Flow;

    /// The connection closed without the format's own end marker.
    fn closed(&mut self, out: &mut Vec<Result<StreamEvent, AiError>>);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Flow {
    More,
    /// The response is over; nothing after this event matters.
    Done,
}

/// The body of a response as it arrives.
pub(super) type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send>>;

/// The events in the body of a response, as `decoder` reads them. The
/// stream ends after the response does, with the first error, or with
/// [`AiError::Cancelled`] once `cancel` is cancelled; the connection is
/// closed when it is dropped.
pub(super) fn events(
    body: ByteStream,
    decoder: impl Decode,
    cancel: CancellationToken,
) -> EventStream {
    struct Reading<D> {
        source: Pin<Box<dyn Stream<Item = Result<SseEvent, AiError>> + Send>>,
        decoder: D,
        ready: VecDeque<Result<StreamEvent, AiError>>,
        over: bool,
        cancel: CancellationToken,
    }

    let reading = Reading {
        source: Box::pin(sse::events(body)),
        decoder,
        ready: VecDeque::new(),
        over: false,
        cancel,
    };
    stream::unfold(reading, |mut reading| async move {
        loop {
            if let Some(item) = reading.ready.pop_front() {
                if item.is_err() {
                    reading.over = true;
                    reading.ready.clear();
                }
                return Some((item, reading));
            }
            if reading.over {
                return None;
            }
            let next = tokio::select! {
                biased;
                () = reading.cancel.cancelled() => {
                    reading.over = true;
                    return Some((Err(AiError::Cancelled), reading));
                }
                next = reading.source.next() => next,
            };
            let mut decoded = Vec::new();
            match next {
                Some(Ok(event)) => {
                    if reading.decoder.event(event, &mut decoded) == Flow::Done {
                        reading.over = true;
                    }
                }
                Some(Err(error)) => {
                    reading.over = true;
                    decoded.push(Err(error));
                }
                None => {
                    reading.over = true;
                    reading.decoder.closed(&mut decoded);
                }
            }
            reading.ready.extend(decoded);
        }
    })
    .boxed()
}
