//! The API's errors as [`AiError`]s.
//!
//! An error arrives as an HTTP status with a JSON body, or as an `error`
//! event inside a stream that had started with 200. Both carry the same
//! object; what to do about it is decided from the status, the error type
//! and the error code, never from the message, which is prose for a person
//! and changes.

use gpterminal_core::settings::ProviderKind;
use reqwest::header::HeaderMap;
use serde::Deserialize;

use crate::error::{AiError, ApiError, parse_retry_after};

/// The 429 that waiting does not cure: the organisation's spend limit is
/// reached, and requests fail until it is raised or the month ends.
const SPEND_LIMIT_REACHED: &str = "enforced_spend_limit_reached";

#[derive(Debug, Deserialize)]
pub(super) struct WireError {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    message: String,
    #[serde(default)]
    details: Option<WireErrorDetails>,
}

#[derive(Debug, Deserialize)]
struct WireErrorDetails {
    #[serde(default)]
    error_code: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ErrorBody {
    error: WireError,
}

impl WireError {
    fn is_permanent(&self) -> bool {
        self.details
            .as_ref()
            .and_then(|details| details.error_code.as_deref())
            == Some(SPEND_LIMIT_REACHED)
    }
}

/// A response with an error status. A body that is not the API's error
/// object (a proxy's HTML page) leaves the message empty.
pub(super) fn from_response(status: u16, headers: &HeaderMap, body: &[u8]) -> AiError {
    let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    let mut error = ApiError::new(ProviderKind::Anthropic, status, "")
        .with_retry_after(header("retry-after").and_then(parse_retry_after));
    // The API's own verdict on this response, which its SDKs obey.
    let mut permanent = header("x-should-retry") == Some("false");
    if let Ok(ErrorBody { error: wire }) = serde_json::from_slice(body) {
        permanent |= wire.is_permanent();
        error.message = wire.message;
        if !wire.kind.is_empty() {
            error.code = Some(wire.kind);
        }
    }
    if permanent {
        error = error.permanent();
    }
    AiError::Api(error)
}

/// An `error` event. It has no status of its own, so it gets the one its
/// type is documented with and is then classified like the HTTP error:
/// an `overloaded_error` at the start of a stream is retried like a 529.
pub(super) fn in_stream(wire: WireError) -> AiError {
    let status = match wire.kind.as_str() {
        "invalid_request_error" => Some(400),
        "authentication_error" => Some(401),
        "billing_error" => Some(402),
        "permission_error" => Some(403),
        "not_found_error" => Some(404),
        "conflict_error" => Some(409),
        "request_too_large" => Some(413),
        "rate_limit_error" => Some(429),
        "api_error" => Some(500),
        "timeout_error" => Some(504),
        "overloaded_error" => Some(529),
        _ => None,
    };
    let permanent = wire.is_permanent();
    let mut error = ApiError::in_stream(ProviderKind::Anthropic, wire.message);
    error.status = status;
    if !wire.kind.is_empty() {
        error.code = Some(wire.kind);
    }
    if permanent {
        error = error.permanent();
    }
    AiError::Api(error)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use reqwest::header::HeaderValue;

    use super::*;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        pairs
            .iter()
            .map(|(name, value)| {
                (
                    reqwest::header::HeaderName::from_static(name),
                    HeaderValue::from_static(value),
                )
            })
            .collect()
    }

    fn api(error: AiError) -> ApiError {
        match error {
            AiError::Api(api) => api,
            other => panic!("not an API error: {other:?}"),
        }
    }

    #[test]
    fn a_rate_limit_is_retryable_and_carries_the_wait() {
        let body = br#"{"type":"error","error":{"type":"rate_limit_error","message":"Slow down."},"request_id":"req_1"}"#;
        let error = from_response(429, &headers(&[("retry-after", "12")]), body);
        assert!(error.is_retryable());
        assert_eq!(error.retry_after(), Some(Duration::from_secs(12)));
        assert_eq!(error.kind(), "rate_limit");
        let error = api(error);
        assert_eq!(error.code.as_deref(), Some("rate_limit_error"));
        assert_eq!(error.message, "Slow down.");
        assert_eq!(error.to_string(), "anthropic API error 429: Slow down.");
    }

    #[test]
    fn a_reached_spend_limit_is_not_retried() {
        let body = br#"{"type":"error","error":{"type":"rate_limit_error","message":"You have reached your API usage limits.","details":{"error_code":"enforced_spend_limit_reached"}}}"#;
        let error = from_response(429, &HeaderMap::new(), body);
        assert!(!error.is_retryable());
        assert_eq!(error.kind(), "quota");
    }

    #[test]
    fn a_ramp_limit_is_an_ordinary_rate_limit() {
        let body = br#"{"type":"error","error":{"type":"rate_limit_error","message":"Ramping up.","details":{"error_code":"ramp_limit_exceeded"}}}"#;
        let error = from_response(429, &headers(&[("retry-after", "3")]), body);
        assert!(error.is_retryable());
        assert_eq!(error.retry_after(), Some(Duration::from_secs(3)));
    }

    #[test]
    fn the_api_can_forbid_a_retry_of_a_server_error() {
        let body = br#"{"type":"error","error":{"type":"api_error","message":"Internal error."}}"#;
        assert!(from_response(500, &HeaderMap::new(), body).is_retryable());
        let told = headers(&[("x-should-retry", "false")]);
        assert!(!from_response(500, &told, body).is_retryable());
    }

    #[test]
    fn overload_and_gateway_errors_are_retryable_whatever_the_body() {
        let overloaded =
            br#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;
        assert!(from_response(529, &HeaderMap::new(), overloaded).is_retryable());

        let page = from_response(502, &HeaderMap::new(), b"<html>Bad Gateway</html>");
        assert!(page.is_retryable());
        let page = api(page);
        assert_eq!(page.message, "");
        assert_eq!(page.code, None);
        assert_eq!(page.to_string(), "anthropic API error 502");
    }

    #[test]
    fn request_errors_are_final_and_keep_their_kind() {
        for (status, kind, expected) in [
            (400, "invalid_request_error", "api"),
            (401, "authentication_error", "auth"),
            (402, "billing_error", "api"),
            (403, "permission_error", "auth"),
            (404, "not_found_error", "api"),
            (413, "request_too_large", "api"),
        ] {
            let body = format!(r#"{{"type":"error","error":{{"type":"{kind}","message":"no"}}}}"#);
            let error = from_response(status, &HeaderMap::new(), body.as_bytes());
            assert!(!error.is_retryable(), "{status}");
            assert_eq!(error.kind(), expected, "{status}");
            assert_eq!(api(error).code.as_deref(), Some(kind));
        }
    }

    #[test]
    fn an_error_event_is_classified_by_the_status_of_its_type() {
        let event = |kind: &str| {
            in_stream(WireError {
                kind: kind.to_owned(),
                message: "Overloaded".to_owned(),
                details: None,
            })
        };
        let overloaded = event("overloaded_error");
        assert!(overloaded.is_retryable());
        assert_eq!(overloaded.status(), Some(529));
        assert_eq!(
            overloaded.to_string(),
            "anthropic API error 529: Overloaded"
        );

        assert!(event("api_error").is_retryable());
        assert!(event("rate_limit_error").is_retryable());
        assert!(!event("invalid_request_error").is_retryable());
        assert_eq!(event("authentication_error").kind(), "auth");

        let unknown = event("mystery_error");
        assert_eq!(unknown.status(), None);
        assert!(!unknown.is_retryable());
        assert_eq!(api(unknown).code.as_deref(), Some("mystery_error"));
    }
}
