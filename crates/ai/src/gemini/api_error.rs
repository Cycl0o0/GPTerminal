//! Gemini's error object, which is the same for an error status and for an
//! error sent inside a stream that had started with 200.
//!
//! It is read field by field from the parsed JSON rather than into a type:
//! a gateway in front of the API may answer in a shape of its own, and
//! whatever of the documented shape is there should still be used.

use std::time::Duration;

use gpterminal_core::settings::ProviderKind;
use serde_json::Value;

use super::printable;
use crate::error::{ApiError, parse_retry_after};

#[cfg(test)]
mod tests;

/// The error of a response with an error status. `body` is whatever came
/// with it, possibly a proxy's HTML page.
pub(super) fn from_response(status: u16, retry_after: Option<Duration>, body: &str) -> ApiError {
    let body: Value = serde_json::from_str(body).unwrap_or_default();
    describe(
        Some(status),
        retry_after,
        body.get("error").unwrap_or(&Value::Null),
    )
}

/// The error of a stream chunk. Its `code` is the HTTP status the error
/// would have had, so it is classified, and retried, like one.
pub(super) fn in_stream(error: &Value) -> ApiError {
    let status = error
        .get("code")
        .and_then(Value::as_u64)
        .and_then(|code| u16::try_from(code).ok());
    describe(status, None, error)
}

fn describe(status: Option<u16>, retry_after: Option<Duration>, error: &Value) -> ApiError {
    let field = |name: &str| error.get(name).and_then(Value::as_str);
    let details = error
        .get("details")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let detail = |name: &str| details.iter().find_map(|detail| detail.get(name)?.as_str());

    // `google.rpc.ErrorInfo` names the cause more exactly than the status.
    let reason = detail("reason");
    // Google APIs attach a `google.rpc.RetryInfo` to quota errors, with the
    // wait as seconds and a unit (`36s`). The Gemini documentation promises
    // neither it nor a `Retry-After` header; each is used when present.
    let retry_delay =
        detail("retryDelay").and_then(|delay| parse_retry_after(delay.strip_suffix('s')?));

    let message = printable(field("message").unwrap_or_default());
    let mut api_error = match status {
        Some(status) => ApiError::new(ProviderKind::Gemini, status, message),
        None => ApiError::in_stream(ProviderKind::Gemini, message),
    }
    .with_retry_after(retry_after.or(retry_delay));
    if let Some(code) = reason.or(field("status")) {
        api_error = api_error.with_code(printable(code));
    }
    // A wrong key is answered with 400 INVALID_ARGUMENT. Callers tell an
    // authentication failure from a bad request by the status, so it is
    // reported as the 401 it stands for.
    if reason == Some("API_KEY_INVALID") {
        api_error = api_error.with_status(401);
    }
    api_error
}
