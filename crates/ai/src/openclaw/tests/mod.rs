//! The provider against a scripted gateway on a local port. The frames are
//! the ones of the gateway protocol as the Go SDK defines them.

use futures_util::StreamExt;
use gpterminal_core::env::MapEnv;
use gpterminal_core::paths::Paths;
use gpterminal_core::settings::Overrides;
use serde_json::{Value, json};

use super::*;
use crate::provider::StreamEvent;
use crate::types::{Message, StopReason};
use crate::websocket::testing::{Listener, Peer, within};

mod connecting;
mod requests;
mod turns;

const TOKEN: &str = "gateway-token-for-tests";

fn settings(vars: &[(&str, &str)]) -> Settings {
    let dir = tempfile::tempdir().unwrap();
    let env: MapEnv = vars.iter().copied().collect();
    Settings::load(&Paths::at(dir.path()), &env, &Overrides::default()).unwrap()
}

/// A provider for the gateway behind `listener`, configured the way the
/// README tells users to: an `http` address and a token.
fn provider(listener: &Listener) -> OpenClaw {
    let url = listener.url("http");
    OpenClaw::from_settings(&settings(&[
        ("OPENCLAW_URL", &url),
        ("OPENCLAW_TOKEN", TOKEN),
    ]))
    .unwrap()
}

/// A turn of the conversation `work`.
fn turn(text: &str) -> ChatRequest {
    let mut request = ChatRequest::new("openclaw", vec![Message::user(text)]);
    request.session = Some("work".to_owned());
    request
}

/// The session key the gateway sees for [`turn`].
const WORK: &str = "gpterminal-work";

/// Plays the gateway's part of the handshake and returns the `connect`
/// request as the client wrote it.
async fn greet(peer: &mut Peer, tick_ms: u64) -> String {
    peer.send(json!({
        "type": "event",
        "event": "connect.challenge",
        "payload": {"nonce": "nonce-1", "ts": 1_765_271_640_000_u64},
    }))
    .await;
    let connect = peer.receive_text().await;
    peer.send(hello(tick_ms)).await;
    connect
}

/// The `hello-ok` response of the SDK's documentation.
fn hello(tick_ms: u64) -> Value {
    json!({
        "type": "res",
        "id": "go-1",
        "ok": true,
        "payload": {
            "type": "hello-ok",
            "protocol": 3,
            "server": {"version": "mock-1.0.0", "connId": "conn-1"},
            "features": {"methods": ["chat.send", "chat.history"], "events": ["tick", "chat"]},
            "snapshot": {
                "presence": [],
                "health": {},
                "stateVersion": {"presence": 1, "health": 1},
                "uptimeMs": 0,
                "authMode": "token",
            },
            "policy": {"maxPayload": 26_214_400, "maxBufferedBytes": 52_428_800, "tickIntervalMs": tick_ms},
        },
    })
}

/// Handshake, then the `chat.send` request of the client.
async fn take_message(peer: &mut Peer) -> Value {
    greet(peer, 30_000).await;
    peer.receive().await
}

/// The acknowledgement of `chat.send` that names the run.
fn started(run_id: &str) -> Value {
    json!({"type": "res", "id": "go-2", "ok": true, "payload": {"runId": run_id, "status": "started"}})
}

fn chat(run_id: &str, state: &str, message: Value) -> Value {
    json!({
        "type": "event",
        "event": "chat",
        "payload": {"runId": run_id, "sessionKey": WORK, "seq": 1, "state": state, "message": message},
    })
}

/// An assistant message with one text block, the shape a gateway streams.
fn says(text: &str) -> Value {
    json!({"role": "assistant", "content": [{"type": "text", "text": text}]})
}

/// Acknowledges the message and answers it with `text` in one go.
async fn answer(peer: &mut Peer, text: &str) {
    peer.send(started("r1")).await;
    peer.send(chat("r1", "final", says(text))).await;
}

fn tool(run_id: &str, data: Value) -> Value {
    json!({
        "type": "event",
        "event": "agent",
        "payload": {"runId": run_id, "seq": 5, "stream": "tool", "ts": 1_765_271_641_000_u64, "data": data},
    })
}

/// What the stream of a turn yields first: the session key, for the caller
/// to store.
fn session(key: &str) -> StreamEvent {
    StreamEvent::ProviderState(json!({ "session_key": key }))
}

fn text(text: &str) -> StreamEvent {
    StreamEvent::Text(text.to_owned())
}

/// Everything a stream yields: its events, and the error it ended with.
async fn drain(mut stream: EventStream) -> (Vec<StreamEvent>, Option<AiError>) {
    let mut events = Vec::new();
    while let Some(item) = within(stream.next()).await {
        match item {
            Ok(event) => events.push(event),
            Err(error) => {
                assert!(
                    within(stream.next()).await.is_none(),
                    "an error ends the stream"
                );
                return (events, Some(error));
            }
        }
    }
    (events, None)
}

/// The error of a call that must not get as far as a stream.
async fn failure(provider: &OpenClaw, request: &ChatRequest) -> AiError {
    match within(provider.stream(request, CancellationToken::new())).await {
        Ok(_) => panic!("the call went through"),
        Err(error) => error,
    }
}
