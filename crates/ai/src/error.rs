//! What can go wrong between a request and its answer, with enough structure
//! for the client to decide (retry or not) and for the binary to explain
//! (message, one hint, exit code).
//!
//! Providers build these themselves from what they see on the wire. Nothing
//! here depends on an SDK's error types: whether a failure is worth retrying
//! is read off the HTTP status alone, so a proxy's HTML 502 page and a
//! provider's JSON 529 are treated alike.

use std::fmt;
use std::time::Duration;

use gpterminal_core::error::{Explain, exit};
use gpterminal_core::settings::{self, ProviderKind};
use gpterminal_core::usage::BudgetExceeded;

use crate::types::StopReason;

/// The statuses a later attempt can cure.
const RETRYABLE_STATUSES: [u16; 8] = [408, 409, 429, 500, 502, 503, 504, 529];

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum AiError {
    /// The provider answered with an error.
    #[error(transparent)]
    Api(#[from] ApiError),

    /// The connection could not be made or broke.
    #[error("network error: {message}")]
    Network { message: String },

    /// Nothing arrived in time.
    #[error("{stage}")]
    Timeout { stage: TimeoutStage },

    /// The provider cannot be used as configured: a credential or an
    /// endpoint is missing or malformed.
    #[error("{message}")]
    Config {
        provider: ProviderKind,
        message: String,
        hint: Option<String>,
    },

    /// The request could not be put together, so nothing was sent: a key
    /// or an address holds a character that cannot go on the wire.
    #[error("cannot build the request: {message}")]
    InvalidRequest { message: String },

    /// The reply was not in the format the API documents.
    #[error("cannot read {what}: {detail}")]
    Decode { what: String, detail: String },

    /// The provider or model cannot do what was asked. Raised before a
    /// request that would only be rejected.
    #[error("{feature} is not supported with {provider}")]
    Unsupported {
        provider: ProviderKind,
        feature: String,
        hint: Option<String>,
    },

    /// The monthly cost limit is reached; no request was made.
    #[error(transparent)]
    Budget(#[from] BudgetExceeded),

    /// The model stopped before finishing, for a caller that needs the whole
    /// answer (a one-shot command parsing the reply).
    #[error("{}", incomplete_message(.reason, .detail))]
    Incomplete {
        reason: StopReason,
        detail: Option<String>,
    },

    /// The model ended its turn without saying or calling anything.
    #[error("the model returned an empty answer")]
    EmptyResponse,

    #[error("cancelled")]
    Cancelled,
}

/// An error reported by the provider's API: an HTTP error status, or an
/// error event inside a stream that had started with 200.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    pub provider: ProviderKind,
    /// `None` for an error that arrived inside a stream. A provider that
    /// documents the status its in-stream error stands for (Anthropic's
    /// `overloaded_error` is a 529) sets that status, so the error is
    /// classified like the HTTP one.
    pub status: Option<u16>,
    /// The provider's machine-readable name for the failure
    /// (`rate_limit_error`, `insufficient_quota`, `RESOURCE_EXHAUSTED`).
    pub code: Option<String>,
    /// The provider's own message; empty when the body was not in the
    /// provider's error format (a proxy's HTML page).
    pub message: String,
    /// How long the server asked to wait, from `Retry-After`.
    pub retry_after: Option<Duration>,
    /// The provider said another attempt cannot succeed: the quota or the
    /// spending limit is exhausted, or it sent `x-should-retry: false`.
    pub permanent: bool,
}

impl ApiError {
    pub fn new(provider: ProviderKind, status: u16, message: impl Into<String>) -> ApiError {
        ApiError {
            provider,
            status: Some(status),
            code: None,
            message: message.into(),
            retry_after: None,
            permanent: false,
        }
    }

    /// An error event inside a stream, with no status of its own.
    pub fn in_stream(provider: ProviderKind, message: impl Into<String>) -> ApiError {
        ApiError {
            provider,
            status: None,
            code: None,
            message: message.into(),
            retry_after: None,
            permanent: false,
        }
    }

    pub fn with_status(mut self, status: u16) -> ApiError {
        self.status = Some(status);
        self
    }

    pub fn with_code(mut self, code: impl Into<String>) -> ApiError {
        self.code = Some(code.into());
        self
    }

    pub fn with_retry_after(mut self, retry_after: Option<Duration>) -> ApiError {
        self.retry_after = retry_after;
        self
    }

    pub fn permanent(mut self) -> ApiError {
        self.permanent = true;
        self
    }

    fn is_retryable(&self) -> bool {
        !self.permanent
            && self
                .status
                .is_some_and(|status| RETRYABLE_STATUSES.contains(&status))
    }

    fn kind(&self) -> &'static str {
        match self.status {
            Some(401 | 403) => "auth",
            Some(429) if self.permanent => "quota",
            Some(429) => "rate_limit",
            _ => "api",
        }
    }

    fn hint(&self) -> Option<String> {
        let hint = match self.status? {
            // API calls follow no redirect (see `gpterminal_core::http`).
            300..=399 => {
                "the endpoint redirects instead of answering; set its base URL to the address \
                 that serves the API itself (`gpterminal doctor` shows which endpoint is used)"
                    .to_owned()
            }
            401 => format!(
                "set a valid key with `gpterminal config set {}`",
                credential_setting(self.provider)
            ),
            403 => {
                "check that the key may use this model, or pick another from `gpterminal models`"
                    .to_owned()
            }
            404 => "check the model name against `gpterminal models`".to_owned(),
            413 => "shorten the input, or run `/compact` in a conversation".to_owned(),
            429 if self.permanent => {
                "the account is out of quota; check the plan and billing with the provider"
                    .to_owned()
            }
            429 => match self.retry_after {
                Some(wait) => format!("try again in {}s", wait.as_secs().max(1)),
                None => "wait a moment and try again".to_owned(),
            },
            408 | 500..=599 => "the provider is having trouble; try again in a moment".to_owned(),
            _ => return None,
        };
        Some(hint)
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} API error", self.provider)?;
        if let Some(status) = self.status {
            write!(f, " {status}")?;
        }
        match (self.message.is_empty(), &self.code) {
            (false, _) => write!(f, ": {}", self.message),
            (true, Some(code)) => write!(f, " ({code})"),
            (true, None) => Ok(()),
        }
    }
}

impl std::error::Error for ApiError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeoutStage {
    /// The connection was not established in time.
    Connect,
    /// The connection is up but the provider went silent.
    Response,
    /// The answer was not complete when the time its caller gave it was up
    /// ([`Client::with_deadline`](crate::Client::with_deadline)). The
    /// provider may have been answering all along.
    Deadline,
}

impl fmt::Display for TimeoutStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            TimeoutStage::Connect => "timed out connecting to the provider",
            TimeoutStage::Response => "the provider stopped responding",
            TimeoutStage::Deadline => "the answer took longer than this command waits",
        })
    }
}

fn incomplete_message(reason: &StopReason, detail: &Option<String>) -> String {
    let notice = reason.notice().unwrap_or("the model stopped early");
    match detail.as_deref().filter(|detail| !detail.is_empty()) {
        Some(detail) => format!("{notice}: {detail}"),
        None => notice.to_owned(),
    }
}

/// The setting that holds the credential sent to `provider`.
fn credential_setting(provider: ProviderKind) -> &'static str {
    match provider {
        ProviderKind::OpenAi => "api_key",
        ProviderKind::Anthropic => "anthropic_api_key",
        ProviderKind::Gemini => "gemini_api_key",
        ProviderKind::OpenClaw => "openclaw_token",
    }
}

impl AiError {
    /// No credential is configured for `provider`.
    pub fn missing_credential(provider: ProviderKind) -> AiError {
        let setting = credential_setting(provider);
        let variable = settings::lookup(setting).and_then(|key| key.env.first().copied());
        let message = match provider {
            ProviderKind::OpenClaw => "no gateway token or password configured for openclaw".into(),
            _ => format!("no API key configured for {provider}"),
        };
        let hint = match variable {
            Some(variable) => format!("run `gpterminal setup` or set {variable}"),
            None => "run `gpterminal setup`".to_owned(),
        };
        AiError::Config {
            provider,
            message,
            hint: Some(hint),
        }
    }

    pub fn unsupported(provider: ProviderKind, feature: impl Into<String>) -> AiError {
        AiError::Unsupported {
            provider,
            feature: feature.into(),
            hint: None,
        }
    }

    /// `what` names the thing that could not be read (`the anthropic stream
    /// event`, `the model list`).
    pub fn decode(what: impl Into<String>, detail: impl fmt::Display) -> AiError {
        AiError::Decode {
            what: what.into(),
            detail: detail.to_string(),
        }
    }

    pub fn network(message: impl fmt::Display) -> AiError {
        AiError::Network {
            message: message.to_string(),
        }
    }

    /// Whether the same request may succeed if sent again: a transient
    /// status (408, 409, 429 unless the quota is exhausted, 500, 502, 503,
    /// 504, 529), a network failure, or a connection that was not made or
    /// went silent in time. A caller's own deadline is not one of these:
    /// the retries had their share of it. When a retry is allowed at all is
    /// the rule of [`Provider::stream`](crate::Provider::stream).
    pub fn is_retryable(&self) -> bool {
        match self {
            AiError::Api(api) => api.is_retryable(),
            AiError::Network { .. } => true,
            AiError::Timeout { stage } => *stage != TimeoutStage::Deadline,
            _ => false,
        }
    }

    pub fn status(&self) -> Option<u16> {
        match self {
            AiError::Api(api) => api.status,
            _ => None,
        }
    }

    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            AiError::Api(api) => api.retry_after,
            _ => None,
        }
    }

    /// A stable, machine-readable name for the failure, for JSON reports and
    /// GUI clients that must not match on message text.
    pub fn kind(&self) -> &'static str {
        match self {
            AiError::Api(api) => api.kind(),
            AiError::Network { .. } => "network",
            AiError::Timeout { .. } => "timeout",
            AiError::Config { .. } => "config",
            AiError::InvalidRequest { .. } => "invalid_request",
            AiError::Decode { .. } => "decode",
            AiError::Unsupported { .. } => "unsupported",
            AiError::Budget(_) => "budget",
            AiError::Incomplete { .. } => "incomplete",
            AiError::EmptyResponse => "empty_response",
            AiError::Cancelled => "cancelled",
        }
    }

    /// The one next step that would fix this, if there is one.
    pub fn hint(&self) -> Option<String> {
        match self {
            AiError::Api(api) => api.hint(),
            AiError::Network { .. } => Some(
                "check the connection; `gpterminal doctor` shows which endpoint is used".to_owned(),
            ),
            AiError::Timeout {
                stage: TimeoutStage::Deadline,
            } => Some("try again, or pass a faster model with `--model <id>`".to_owned()),
            AiError::Timeout { .. } => {
                Some("try again; `gpterminal doctor --online` tests the endpoint".to_owned())
            }
            AiError::Config { hint, .. } | AiError::Unsupported { hint, .. } => hint.clone(),
            AiError::InvalidRequest { .. } => Some(
                "check the configured key and endpoint for stray characters; `gpterminal config list` shows where each comes from"
                    .to_owned(),
            ),
            AiError::Incomplete {
                reason: StopReason::MaxTokens,
                ..
            } => Some("raise the limit with `gpterminal config set max_tokens <n>`".to_owned()),
            AiError::Incomplete {
                reason: StopReason::ContextWindow,
                ..
            } => Some("shorten the input, or run `/compact` in a conversation".to_owned()),
            AiError::Decode { .. }
            | AiError::Budget(_)
            | AiError::Incomplete { .. }
            | AiError::EmptyResponse
            | AiError::Cancelled => None,
        }
    }
}

impl Explain for AiError {
    fn hint(&self) -> Option<String> {
        AiError::hint(self)
    }

    fn exit_code(&self) -> u8 {
        match self {
            AiError::Cancelled => exit::INTERRUPTED,
            _ => exit::FAILURE,
        }
    }
}

impl From<reqwest::Error> for AiError {
    fn from(error: reqwest::Error) -> AiError {
        if error.is_timeout() {
            let stage = if error.is_connect() {
                TimeoutStage::Connect
            } else {
                TimeoutStage::Response
            };
            return AiError::Timeout { stage };
        }
        // The innermost cause is the part worth reading ("connection
        // refused", "invalid peer certificate"). reqwest's own text wraps it
        // in layers and names the URL, which may carry a key in its query.
        let mut cause: &(dyn std::error::Error + 'static) = &error;
        let mut unparsable = false;
        while let Some(inner) = cause.source() {
            unparsable |= inner.is::<serde_json::Error>();
            cause = inner;
        }
        if error.is_builder() {
            // Nothing went out, and nothing will however often it is tried.
            AiError::InvalidRequest {
                message: cause.to_string(),
            }
        } else if error.is_decode() && unparsable {
            AiError::decode("the response body", cause)
        } else {
            // reqwest files every failure to read a body under "decode",
            // also a connection that broke half-way; only a body that
            // arrived and did not parse is a decoding problem.
            AiError::network(cause)
        }
    }
}

/// Reads a `Retry-After` header given in seconds. The date form, which no
/// provider we speak to sends, yields `None` and the caller falls back to
/// its own backoff.
pub fn parse_retry_after(value: &str) -> Option<Duration> {
    let seconds: f64 = value.trim().parse().ok()?;
    Duration::try_from_secs_f64(seconds).ok()
}

#[cfg(test)]
mod tests;
