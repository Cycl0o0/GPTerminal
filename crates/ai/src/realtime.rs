//! OpenAI's Realtime API over a WebSocket: live transcription of microphone
//! audio, and speech synthesis with the models that take the place of
//! `/v1/audio/speech`.
//!
//! Neither depends on the chat provider. They use the OpenAI key and the
//! endpoints of their own settings, and an endpoint that is not OpenAI's
//! needs no key.
//!
//! Audio is the same in both directions: PCM, signed 16-bit little-endian,
//! mono, [`SAMPLE_RATE`] samples a second.

mod speech;
mod transcription;

#[cfg(test)]
mod tests;

use std::borrow::Cow;
use std::time::Duration;

use futures_util::StreamExt;
use gpterminal_core::redact::Redactor;
use gpterminal_core::settings::{ProviderKind, Secret, Settings};
use serde_json::Value;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use url::Url;

use crate::error::{AiError, ApiError};
use crate::types::Usage;
use crate::websocket::{self, OpenError, Socket, transport_error};

pub use speech::{Speech, SpeechRequest};
pub use transcription::{TranscriptEvent, TranscriptStream, TranscriptionOptions};

/// Samples per second of the audio sent and received.
pub const SAMPLE_RATE: u32 = 24_000;

const OPENAI_HOST: &str = "api.openai.com";

/// How long the transcripts of audio already sent are waited for once the
/// audio has ended.
const DRAIN_LIMIT: Duration = Duration::from_secs(10);

/// How long the service may take to confirm a session's configuration.
const CONFIRM_LIMIT: Duration = Duration::from_secs(10);

/// How long one event may take to be written. A service that reads is
/// done with 100 ms of audio in far less; one that takes this long has
/// stopped reading.
const WRITE_LIMIT: Duration = Duration::from_secs(10);

/// A client for both uses of the Realtime API. Cheap to build: nothing is
/// connected until a session starts.
pub struct Realtime {
    transcription_endpoint: String,
    speech_endpoint: String,
    api_key: Option<Secret>,
    /// `None` when `GPTERMINAL_REDACT` turned redaction off.
    redactor: Option<Redactor>,
    confirm_limit: Duration,
    write_limit: Duration,
    drain_limit: Duration,
}

impl Realtime {
    /// Transcription goes to [`Settings::realtime_endpoint`] and speech to
    /// [`Settings::t2s_realtime_endpoint`]. `redactor` is the one built for
    /// the process with [`Redactor::for_session`]; it masks what a session
    /// sends as text (the text to read, the speaking style, a transcription
    /// prompt), unless the settings turned redaction off.
    pub fn from_settings(settings: &Settings, redactor: Redactor) -> Realtime {
        Realtime {
            transcription_endpoint: settings.realtime_endpoint(),
            speech_endpoint: settings.t2s_realtime_endpoint(),
            api_key: settings.api_key().cloned(),
            redactor: settings.redact_requests().then_some(redactor),
            confirm_limit: CONFIRM_LIMIT,
            write_limit: WRITE_LIMIT,
            drain_limit: DRAIN_LIMIT,
        }
    }

    fn redacted<'a>(&self, text: &'a str) -> Cow<'a, str> {
        match &self.redactor {
            Some(redactor) => redactor.redact(text),
            None => Cow::Borrowed(text),
        }
    }

    /// Connects to `endpoint` for the kind of session `parameter` selects.
    async fn open(&self, endpoint: &str, parameter: (&str, &str)) -> Result<Socket, AiError> {
        let url = session_url(endpoint, parameter)?;
        let mut request = url
            .as_str()
            .into_client_request()
            .map_err(transport_error)?;
        match &self.api_key {
            Some(key) => {
                let mut bearer = HeaderValue::from_str(&format!("Bearer {}", key.expose()))
                    .map_err(|_| AiError::InvalidRequest {
                        message: "the API key holds a character that cannot go into a header"
                            .to_owned(),
                    })?;
                bearer.set_sensitive(true);
                request.headers_mut().insert(AUTHORIZATION, bearer);
            }
            None if url.host_str() == Some(OPENAI_HOST) => {
                return Err(AiError::missing_credential(ProviderKind::OpenAi));
            }
            None => {}
        }
        match websocket::open(request, WebSocketConfig::default()).await {
            Ok(socket) => Ok(socket),
            Err(OpenError::Refused {
                status,
                body,
                retry_after,
            }) => Err(refused(status, &body, retry_after)),
            Err(OpenError::Failed(error)) => Err(error),
        }
    }
}

/// The address of a session: the endpoint with a WebSocket scheme and the
/// one query parameter that says what the session is for. A stored URL may
/// carry other parameters, which are kept, and may carry a session kind of
/// its own, which is replaced: `intent` and `model` exclude each other.
fn session_url(endpoint: &str, parameter: (&str, &str)) -> Result<Url, AiError> {
    let invalid = || AiError::Config {
        provider: ProviderKind::OpenAi,
        message: "the realtime endpoint is not an http, https, ws or wss address".to_owned(),
        hint: Some(
            "check realtime_url, t2s_base_url and api_base_url with `gpterminal config list`"
                .to_owned(),
        ),
    };
    let mut url = Url::parse(endpoint.trim()).map_err(|_| invalid())?;
    if !websocket::use_websocket_scheme(&mut url) || url.host_str().is_none() {
        return Err(invalid());
    }
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(name, _)| name != "intent" && name != "model")
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    url.query_pairs_mut()
        .clear()
        .extend_pairs(kept)
        .append_pair(parameter.0, parameter.1);
    Ok(url)
}

/// The upgrade was answered with an HTTP error: a wrong key, an unknown
/// path, a rate limit. The body is the API's usual error object.
fn refused(status: u16, body: &str, retry_after: Option<Duration>) -> AiError {
    let details = serde_json::from_str::<Value>(body).unwrap_or_default();
    let details = &details["error"];
    let message = details["message"].as_str().unwrap_or_default();
    let mut refusal =
        ApiError::new(ProviderKind::OpenAi, status, message).with_retry_after(retry_after);
    if let Some(code) = details["code"].as_str().or(details["type"].as_str()) {
        refusal = refusal.with_code(code);
        if code == "insufficient_quota" {
            refusal = refusal.permanent();
        }
    }
    refusal.into()
}

/// The next event of the service. Frames that are not JSON text are
/// skipped; the service closing the connection is an error, because every
/// session here is ended by the client.
async fn next_event(socket: &mut Socket) -> Result<Value, AiError> {
    loop {
        match socket.next().await {
            Some(Ok(Message::Text(text))) => {
                if let Ok(event) = serde_json::from_str(&text) {
                    return Ok(event);
                }
            }
            Some(Ok(Message::Close(frame))) => {
                let reason = frame.as_ref().map(|frame| frame.reason.as_str());
                return Err(match reason.filter(|reason| !reason.is_empty()) {
                    Some(reason) => AiError::network(format!(
                        "the Realtime API closed the connection: {reason}"
                    )),
                    None => closed(),
                });
            }
            Some(Ok(_)) => {}
            Some(Err(error)) => return Err(transport_error(error)),
            None => return Err(closed()),
        }
    }
}

fn closed() -> AiError {
    AiError::network("the Realtime API closed the connection")
}

/// The error of an `error` event, or of a response that failed.
fn api_error(details: &Value) -> AiError {
    let code = details["code"].as_str().or(details["type"].as_str());
    let message = details["message"]
        .as_str()
        .or(code)
        .unwrap_or("the Realtime API reported an error without details");
    let mut error = ApiError::in_stream(ProviderKind::OpenAi, message);
    if let Some(code) = code {
        error = error.with_code(code);
    }
    error.into()
}

/// The tokens of one response or one transcript, text and audio apart: the
/// Realtime API bills the two at rates of their own, so one count for both
/// cannot be priced.
///
/// Each side holds its tokens in the usual classes. Input that is neither
/// (an image) counts as text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RealtimeUsage {
    pub text: Usage,
    pub audio: Usage,
}

/// Token counts as the Realtime API reports them, for a response and for a
/// transcription alike. `None` when there are none, as with transcription
/// models billed by duration.
fn token_usage(usage: &Value) -> Option<RealtimeUsage> {
    let count = |value: &Value| value.as_u64().unwrap_or(0);
    let input = usage["input_tokens"].as_u64()?;
    let output = usage["output_tokens"].as_u64()?;
    let input_details = &usage["input_token_details"];

    let audio_input = count(&input_details["audio_tokens"]).min(input);
    let text_input = input - audio_input;
    let cached = count(&input_details["cached_tokens"]).min(input);
    let audio_cached = count(&input_details["cached_tokens_details"]["audio_tokens"])
        .min(cached)
        .min(audio_input);
    let text_cached = (cached - audio_cached).min(text_input);
    let audio_output = count(&usage["output_token_details"]["audio_tokens"]).min(output);

    Some(RealtimeUsage {
        text: Usage {
            input: text_input - text_cached,
            cached_input: text_cached,
            output: output - audio_output,
            ..Usage::default()
        },
        audio: Usage {
            input: audio_input - audio_cached,
            cached_input: audio_cached,
            output: audio_output,
            ..Usage::default()
        },
    })
}
