//! Opening a connection: the WebSocket upgrade, then the gateway's own
//! handshake. The gateway speaks first with a challenge, the client answers
//! with a `connect` request that carries the shared secret, and the
//! gateway's response to it says how often its heartbeat comes.

use std::time::Duration;

use futures_util::StreamExt;
use gpterminal_core::settings::ProviderKind;
use serde_json::Value;
use serde_json::value::RawValue;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Message, Utf8Bytes};
use url::Url;

use super::protocol::{Auth, CONNECT_ID, ErrorPayload, Frame, Request};
use super::{Credential, refusal};
use crate::error::{AiError, ApiError};
use crate::websocket::{self, OpenError, Socket, transport_error};

/// The heartbeat interval of a gateway that does not name one.
pub(super) const DEFAULT_TICK: Duration = Duration::from_secs(30);

/// A gateway announces payloads of up to 25 MiB; the library's own limit
/// for one frame is below that.
const MAX_FRAME: usize = 64 << 20;

const WRONG_ADDRESS_HINT: &str = "check that openclaw_url is the address of an OpenClaw gateway";

const CREDENTIAL_HINT: &str = "check the gateway credential in openclaw_token or openclaw_password";

const PAIRING_HINT: &str = "gpterminal signs in with openclaw_token or openclaw_password alone; \
     the gateway has to accept that without a paired device";

/// Connects and authenticates. Returns the socket and the gateway's
/// heartbeat interval.
pub(super) async fn connect(
    endpoint: &Url,
    credential: &Credential,
) -> Result<(Socket, Duration), AiError> {
    let request = endpoint
        .as_str()
        .into_client_request()
        .map_err(transport_error)?;
    let config = WebSocketConfig::default().max_frame_size(Some(MAX_FRAME));
    let mut socket = match websocket::open(request, config).await {
        Ok(socket) => socket,
        Err(OpenError::Refused {
            status,
            retry_after,
            ..
        }) => return Err(upgrade_refused(status, retry_after)),
        Err(OpenError::Failed(error)) => return Err(error),
    };

    let opening = next_text(&mut socket).await?;
    if !Frame::parse(&opening).is_some_and(|frame| frame.is_event("connect.challenge")) {
        return Err(AiError::Config {
            provider: ProviderKind::OpenClaw,
            message: "the server at openclaw_url did not open with a gateway challenge".to_owned(),
            hint: Some(WRONG_ADDRESS_HINT.to_owned()),
        });
    }

    let auth = match credential {
        Credential::Token(token) => Auth::Token(token.expose()),
        Credential::Password(password) => Auth::Password(password.expose()),
    };
    websocket::send_json(&mut socket, &Request::connect(auth)).await?;

    // Whatever else the gateway sends before its answer is not for us yet.
    loop {
        let text = next_text(&mut socket).await?;
        let Some(frame) = Frame::parse(&text) else {
            continue;
        };
        if !frame.is_response_to(CONNECT_ID) {
            continue;
        }
        if !frame.ok {
            return Err(rejected(frame.error()));
        }
        let tick = tick_interval(frame.payload)?;
        return Ok((socket, tick));
    }
}

async fn next_text(socket: &mut Socket) -> Result<Utf8Bytes, AiError> {
    loop {
        match socket.next().await {
            Some(Ok(Message::Text(text))) => return Ok(text),
            Some(Ok(Message::Close(_))) | None => {
                return Err(AiError::network(
                    "the gateway closed the connection during the handshake",
                ));
            }
            Some(Ok(_)) => {}
            Some(Err(error)) => return Err(transport_error(error)),
        }
    }
}

/// The heartbeat interval from the `hello-ok` payload, of which nothing
/// else is used.
fn tick_interval(hello: Option<&RawValue>) -> Result<Duration, AiError> {
    let hello: Value = hello
        .and_then(|raw| serde_json::from_str(raw.get()).ok())
        .filter(Value::is_object)
        .ok_or_else(|| AiError::decode("the gateway's hello", "its payload is not an object"))?;
    Ok(hello
        .pointer("/policy/tickIntervalMs")
        .and_then(Value::as_u64)
        .filter(|millis| *millis > 0)
        .map_or(DEFAULT_TICK, Duration::from_millis))
}

/// The server answered the upgrade with plain HTTP. A status that a later
/// attempt can cure is something in front of the gateway having trouble;
/// any other means the address does not lead to a gateway.
fn upgrade_refused(status: u16, retry_after: Option<Duration>) -> AiError {
    let unavailable = ApiError::new(ProviderKind::OpenClaw, status, "")
        .with_retry_after(retry_after)
        .into();
    if AiError::is_retryable(&unavailable) {
        return unavailable;
    }
    AiError::Config {
        provider: ProviderKind::OpenClaw,
        message: format!(
            "the server at openclaw_url answered the WebSocket upgrade with HTTP {status}"
        ),
        hint: Some(WRONG_ADDRESS_HINT.to_owned()),
    }
}

/// The gateway answered `connect` with a refusal.
///
/// The secret is the one thing in that request a user configures, so a
/// refusal points at it unless the gateway's code says otherwise: that it
/// cannot serve anybody right now, or that it wants a paired device, which
/// this client does not have.
fn rejected(error: Option<ErrorPayload>) -> AiError {
    const UNEXPLAINED: &str = "the gateway rejected the connection";
    let code = error.as_ref().and_then(ErrorPayload::code);
    let not_now = error.as_ref().is_some_and(ErrorPayload::is_retryable)
        || matches!(code, Some("UNAVAILABLE" | "AGENT_TIMEOUT"));
    if not_now {
        return refusal(error.as_ref(), UNEXPLAINED).into();
    }
    let hint = match code {
        Some("NOT_PAIRED" | "NOT_LINKED") => PAIRING_HINT,
        _ => CREDENTIAL_HINT,
    };
    let message = match error.as_ref().and_then(ErrorPayload::describe) {
        Some(reason) => format!("{UNEXPLAINED}: {reason}"),
        None => UNEXPLAINED.to_owned(),
    };
    AiError::Config {
        provider: ProviderKind::OpenClaw,
        message,
        hint: Some(hint.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn hello(payload: &Value) -> Result<Duration, AiError> {
        let raw = serde_json::value::to_raw_value(payload).unwrap();
        tick_interval(Some(&raw))
    }

    #[test]
    fn the_heartbeat_interval_comes_from_the_hello_policy() {
        let payload = json!({"type": "hello-ok", "policy": {"tickIntervalMs": 12000}});
        assert_eq!(hello(&payload).unwrap(), Duration::from_secs(12));
    }

    #[test]
    fn a_missing_or_zero_interval_keeps_the_default() {
        for payload in [
            json!({"type": "hello-ok", "policy": {"tickIntervalMs": 0}}),
            json!({"type": "hello-ok", "policy": {}}),
            json!({"type": "hello-ok"}),
            json!({"policy": {"tickIntervalMs": "soon"}}),
        ] {
            assert_eq!(hello(&payload).unwrap(), DEFAULT_TICK, "{payload}");
        }
    }

    #[test]
    fn a_hello_that_is_not_an_object_fails_the_handshake() {
        for payload in [json!("hello-ok"), json!(3), json!(null)] {
            let error = hello(&payload).unwrap_err();
            assert_eq!(error.kind(), "decode", "{payload}");
        }
        assert_eq!(tick_interval(None).unwrap_err().kind(), "decode");
    }

    #[test]
    fn a_refused_upgrade_is_retried_only_when_that_can_help() {
        for status in [502, 503, 504, 429] {
            let error = upgrade_refused(status, Some(Duration::from_secs(3)));
            assert!(error.is_retryable(), "{status}");
            assert_eq!(error.status(), Some(status));
            assert_eq!(error.retry_after(), Some(Duration::from_secs(3)));
        }
        for status in [200, 301, 400, 401, 403, 404, 426] {
            let error = upgrade_refused(status, None);
            assert!(!error.is_retryable(), "{status}");
            assert_eq!(error.kind(), "config");
            assert_eq!(error.hint().as_deref(), Some(WRONG_ADDRESS_HINT));
            assert!(error.to_string().ends_with(&format!("HTTP {status}")));
        }
    }
}
