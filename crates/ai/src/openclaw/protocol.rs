//! The frames of gateway protocol 3 that one chat turn needs.
//!
//! Every frame is a text message holding one JSON object. The requests are
//! written with the field order and the values the Go client of 3.x sent,
//! because which of them a gateway insists on is not documented. What comes
//! back is read leniently: only the fields that are used, and a field of an
//! unexpected type counts as absent instead of spoiling the frame.

use std::time::Duration;

use serde::de::Deserializer;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json::value::RawValue;

const PROTOCOL_VERSION: u32 = 3;

/// Request ids count up from one on every connection. A turn has its own
/// connection, so the ids of its three requests are fixed.
pub(super) const CONNECT_ID: &str = "go-1";
pub(super) const SEND_ID: &str = "go-2";
const ABORT_ID: &str = "go-3";

#[derive(Serialize)]
pub(super) struct Request<P> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: &'static str,
    method: &'static str,
    params: P,
}

impl<'a> Request<Connect<'a>> {
    pub(super) fn connect(auth: Auth<'a>) -> Self {
        Request {
            kind: "req",
            id: CONNECT_ID,
            method: "connect",
            params: Connect {
                min_protocol: PROTOCOL_VERSION,
                max_protocol: PROTOCOL_VERSION,
                client: Client {
                    id: "gateway-client",
                    version: "0.1.0",
                    platform: "go",
                    mode: "backend",
                },
                role: "operator",
                scopes: ["operator.read", "operator.write"],
                caps: ["tool-events"],
                auth,
                locale: "en-US",
                user_agent: "openclaw-go/0.1.0",
            },
        }
    }
}

impl<'a> Request<ChatSend<'a>> {
    pub(super) fn chat_send(params: ChatSend<'a>) -> Self {
        Request {
            kind: "req",
            id: SEND_ID,
            method: "chat.send",
            params,
        }
    }
}

impl<'a> Request<ChatAbort<'a>> {
    pub(super) fn chat_abort(params: ChatAbort<'a>) -> Self {
        Request {
            kind: "req",
            id: ABORT_ID,
            method: "chat.abort",
            params,
        }
    }
}

/// The identity the Go SDK announced. `tool-events` is what makes the
/// gateway send the agent's tool activity to this connection.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Connect<'a> {
    min_protocol: u32,
    max_protocol: u32,
    client: Client,
    role: &'static str,
    scopes: [&'static str; 2],
    caps: [&'static str; 1],
    auth: Auth<'a>,
    locale: &'static str,
    user_agent: &'static str,
}

#[derive(Serialize)]
struct Client {
    id: &'static str,
    version: &'static str,
    platform: &'static str,
    mode: &'static str,
}

/// The shared secret, in the field that names its kind. 3.x sent both kinds
/// as `password`.
#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Auth<'a> {
    Token(&'a str),
    Password(&'a str),
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ChatSend<'a> {
    pub(super) session_key: &'a str,
    pub(super) message: &'a str,
    pub(super) idempotency_key: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ChatAbort<'a> {
    pub(super) session_key: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) run_id: Option<&'a str>,
}

/// Any frame of the gateway: a response (`res`) or an event.
#[derive(Deserialize)]
pub(super) struct Frame<'a> {
    #[serde(rename = "type", default, deserialize_with = "text")]
    kind: Option<String>,
    #[serde(default, deserialize_with = "text")]
    id: Option<String>,
    #[serde(default, deserialize_with = "text")]
    event: Option<String>,
    #[serde(default, deserialize_with = "flag")]
    pub(super) ok: bool,
    #[serde(borrow, default)]
    pub(super) payload: Option<&'a RawValue>,
    #[serde(borrow, default)]
    error: Option<&'a RawValue>,
}

impl<'a> Frame<'a> {
    pub(super) fn parse(text: &'a str) -> Option<Frame<'a>> {
        serde_json::from_str(text).ok()
    }

    pub(super) fn is_event(&self, name: &str) -> bool {
        self.kind.as_deref() == Some("event") && self.event.as_deref() == Some(name)
    }

    pub(super) fn is_response_to(&self, id: &str) -> bool {
        self.kind.as_deref() == Some("res") && self.id.as_deref() == Some(id)
    }

    /// The error of a failed response, when the gateway explained itself.
    pub(super) fn error(&self) -> Option<ErrorPayload> {
        serde_json::from_str(self.error?.get()).ok()
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ErrorPayload {
    #[serde(default, deserialize_with = "text")]
    code: Option<String>,
    #[serde(default, deserialize_with = "text")]
    message: Option<String>,
    #[serde(default, deserialize_with = "flag")]
    retryable: bool,
    #[serde(default, deserialize_with = "count")]
    retry_after_ms: Option<u64>,
}

impl ErrorPayload {
    pub(super) fn code(&self) -> Option<&str> {
        self.code.as_deref()
    }

    pub(super) fn message(&self) -> Option<&str> {
        self.message.as_deref()
    }

    /// The gateway says the same request can succeed when it is sent again.
    pub(super) fn is_retryable(&self) -> bool {
        self.retryable
    }

    /// How long the gateway asks to wait before that.
    pub(super) fn retry_after(&self) -> Option<Duration> {
        self.retry_after_ms.map(Duration::from_millis)
    }

    /// `<code>: <message>`, with whichever of the two is there.
    pub(super) fn describe(&self) -> Option<String> {
        match (self.code(), self.message()) {
            (Some(code), Some(message)) => Some(format!("{code}: {message}")),
            (Some(only), None) | (None, Some(only)) => Some(only.to_owned()),
            (None, None) => None,
        }
    }
}

/// The payload of a `chat` event, and of the response to `chat.send`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Chat<'a> {
    #[serde(default, deserialize_with = "text")]
    pub(super) run_id: Option<String>,
    #[serde(default, deserialize_with = "text")]
    pub(super) session_key: Option<String>,
    #[serde(default, deserialize_with = "text")]
    pub(super) state: Option<String>,
    #[serde(borrow, default)]
    pub(super) message: Option<&'a RawValue>,
    #[serde(default, deserialize_with = "text")]
    pub(super) error_message: Option<String>,
    #[serde(default, deserialize_with = "text")]
    pub(super) stop_reason: Option<String>,
}

/// The payload of an `agent` event.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Agent<'a> {
    #[serde(default, deserialize_with = "text")]
    pub(super) run_id: Option<String>,
    #[serde(default, deserialize_with = "text")]
    pub(super) stream: Option<String>,
    #[serde(borrow, default)]
    pub(super) data: Option<&'a RawValue>,
}

/// The `data` of an agent event on the `tool` stream.
#[derive(Deserialize)]
pub(super) struct ToolActivity<'a> {
    #[serde(default, deserialize_with = "text")]
    pub(super) phase: Option<String>,
    #[serde(default, deserialize_with = "text")]
    pub(super) name: Option<String>,
    #[serde(borrow, default)]
    pub(super) args: Option<&'a RawValue>,
    #[serde(borrow, default)]
    pub(super) result: Option<&'a RawValue>,
}

/// One part of an assistant message, in the order the message has them.
#[derive(Debug, PartialEq)]
pub(super) enum Piece<'a> {
    Text(String),
    ToolUse {
        /// Tells this block from the others of the same reply.
        block: Block,
        name: String,
        /// The arguments exactly as sent; empty when the block has none.
        input: &'a str,
    },
}

/// The identity of a `tool_use` block across the snapshots of one reply:
/// its id, or its place among the tool blocks when it has none.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum Block {
    Id(String),
    Position(usize),
}

#[derive(Deserialize)]
struct MessageObject<'a> {
    #[serde(borrow, default)]
    content: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct ContentBlock<'a> {
    #[serde(rename = "type", default, deserialize_with = "text")]
    kind: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default, deserialize_with = "text")]
    id: Option<String>,
    #[serde(default, deserialize_with = "text")]
    name: Option<String>,
    #[serde(borrow, default)]
    input: Option<&'a RawValue>,
}

/// Reads the `message` of a chat event in each of the shapes gateways send:
/// a plain string, an object whose `content` is a string, or an object whose
/// `content` is a list of blocks. Anything else has no pieces.
pub(super) fn pieces(message: &RawValue) -> Vec<Piece<'_>> {
    if let Some(text) = string(message) {
        return vec![Piece::Text(text)];
    }
    let Ok(MessageObject {
        content: Some(content),
    }) = serde_json::from_str(message.get())
    else {
        return Vec::new();
    };
    if let Some(text) = string(content) {
        return vec![Piece::Text(text)];
    }
    let blocks: Vec<&RawValue> = serde_json::from_str(content.get()).unwrap_or_default();
    let mut tool_blocks = 0;
    blocks
        .into_iter()
        .filter_map(|block| serde_json::from_str::<ContentBlock>(block.get()).ok())
        .filter_map(|block| match block.kind.as_deref() {
            Some("text") => block.text.map(Piece::Text),
            Some("tool_use") => {
                let position = tool_blocks;
                tool_blocks += 1;
                Some(Piece::ToolUse {
                    block: block.id.map_or(Block::Position(position), Block::Id),
                    name: block.name?,
                    input: block.input.map_or("", RawValue::get),
                })
            }
            _ => None,
        })
        .collect()
}

/// The value as text for a reader: what a JSON string says, or the JSON of
/// anything else as it was sent.
pub(super) fn readable(value: &RawValue) -> String {
    string(value).unwrap_or_else(|| value.get().to_owned())
}

fn string(value: &RawValue) -> Option<String> {
    let json = value.get();
    if !json.starts_with('"') {
        return None;
    }
    serde_json::from_str(json).ok()
}

fn flag<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    Ok(Value::deserialize(deserializer)? == Value::Bool(true))
}

/// A whole number that is not negative, or nothing.
fn count<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u64>, D::Error> {
    Ok(Value::deserialize(deserializer)?.as_u64())
}

/// A non-empty string, or nothing when the field holds anything else.
fn text<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    Ok(match Value::deserialize(deserializer)? {
        Value::String(text) if !text.is_empty() => Some(text),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(json: &str) -> &RawValue {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn requests_are_written_field_for_field_as_the_go_client_wrote_them() {
        let send = Request::chat_send(ChatSend {
            session_key: "agent:my-agent:gpterminal-1765271640123",
            message: "hello",
            idempotency_key: "gpt-1765271640123456789",
        });
        assert_eq!(
            serde_json::to_string(&send).unwrap(),
            r#"{"type":"req","id":"go-2","method":"chat.send","params":{"sessionKey":"agent:my-agent:gpterminal-1765271640123","message":"hello","idempotencyKey":"gpt-1765271640123456789"}}"#
        );

        let connect = Request::connect(Auth::Password("s3cret"));
        assert_eq!(
            serde_json::to_string(&connect).unwrap(),
            r#"{"type":"req","id":"go-1","method":"connect","params":{"minProtocol":3,"maxProtocol":3,"client":{"id":"gateway-client","version":"0.1.0","platform":"go","mode":"backend"},"role":"operator","scopes":["operator.read","operator.write"],"caps":["tool-events"],"auth":{"password":"s3cret"},"locale":"en-US","userAgent":"openclaw-go/0.1.0"}}"#
        );
    }

    #[test]
    fn an_abort_names_the_run_only_when_it_is_known() {
        let named = Request::chat_abort(ChatAbort {
            session_key: "gpterminal-1",
            run_id: Some("r1"),
        });
        assert_eq!(
            serde_json::to_string(&named).unwrap(),
            r#"{"type":"req","id":"go-3","method":"chat.abort","params":{"sessionKey":"gpterminal-1","runId":"r1"}}"#
        );
        let unnamed = Request::chat_abort(ChatAbort {
            session_key: "gpterminal-1",
            run_id: None,
        });
        assert_eq!(
            serde_json::to_string(&unnamed).unwrap(),
            r#"{"type":"req","id":"go-3","method":"chat.abort","params":{"sessionKey":"gpterminal-1"}}"#
        );
    }

    #[test]
    fn a_field_of_the_wrong_type_counts_as_absent() {
        let frame =
            Frame::parse(r#"{"type":"res","id":7,"ok":"yes","error":"broken","payload":null}"#)
                .unwrap();
        assert!(!frame.is_response_to("7"));
        assert!(!frame.ok);
        assert!(frame.payload.is_none());
        assert!(frame.error().is_none());

        let chat: Chat =
            serde_json::from_str(r#"{"runId":12,"sessionKey":"","seq":"x","state":"delta"}"#)
                .unwrap();
        assert_eq!(chat.run_id, None);
        assert_eq!(chat.session_key, None);
        assert_eq!(chat.state.as_deref(), Some("delta"));
    }

    #[test]
    fn an_error_is_described_by_whatever_it_holds() {
        let describe = |json: &str| {
            let frame = format!(r#"{{"type":"res","id":"go-1","ok":false,"error":{json}}}"#);
            Frame::parse(&frame).unwrap().error().unwrap().describe()
        };
        assert_eq!(
            describe(r#"{"code":"NOT_PAIRED","message":"pair this device first"}"#).as_deref(),
            Some("NOT_PAIRED: pair this device first")
        );
        assert_eq!(
            describe(r#"{"code":"UNAVAILABLE"}"#).as_deref(),
            Some("UNAVAILABLE")
        );
        assert_eq!(describe(r#"{"message":"no"}"#).as_deref(), Some("no"));
        assert_eq!(describe("{}"), None);
    }

    #[test]
    fn an_error_says_whether_and_when_to_try_again() {
        let error = |json: &str| {
            let frame = format!(r#"{{"type":"res","id":"go-2","ok":false,"error":{json}}}"#);
            Frame::parse(&frame).unwrap().error().unwrap()
        };
        let starting = error(
            r#"{"code":"UNAVAILABLE","message":"gateway is starting","retryable":true,"retryAfterMs":2000}"#,
        );
        assert!(starting.is_retryable());
        assert_eq!(starting.retry_after(), Some(Duration::from_secs(2)));

        let final_word = error(r#"{"code":"INVALID_REQUEST","message":"unknown agent"}"#);
        assert!(!final_word.is_retryable());
        assert_eq!(final_word.retry_after(), None);

        // Fields of the wrong type are absent, not a reason to lose the rest.
        let odd = error(r#"{"code":"UNAVAILABLE","retryable":"yes","retryAfterMs":-5}"#);
        assert_eq!(odd.code(), Some("UNAVAILABLE"));
        assert!(!odd.is_retryable());
        assert_eq!(odd.retry_after(), None);
    }

    #[test]
    fn a_message_is_read_in_every_shape_gateways_send() {
        assert_eq!(pieces(raw(r#""Hello""#)), [Piece::Text("Hello".into())]);
        assert_eq!(
            pieces(raw(r#"{"role":"assistant","content":"hi"}"#)),
            [Piece::Text("hi".into())]
        );
        assert_eq!(
            pieces(raw(
                r#"{"role":"assistant","content":[{"type":"text","text":"Hel"},{"type":"tool_use","id":"t1","name":"exec","input":{"command":"ls"}},{"type":"text","text":"lo"}]}"#
            )),
            [
                Piece::Text("Hel".into()),
                Piece::ToolUse {
                    block: Block::Id("t1".into()),
                    name: "exec".into(),
                    input: r#"{"command":"ls"}"#,
                },
                Piece::Text("lo".into()),
            ]
        );
        for empty in [
            r#"{"role":"assistant","content":[]}"#,
            "{}",
            "null",
            "[1]",
            "42",
        ] {
            assert_eq!(pieces(raw(empty)), [], "{empty}");
        }
    }

    #[test]
    fn blocks_that_cannot_be_read_do_not_hide_the_others() {
        let message = raw(
            r#"{"content":["stray",{"type":"thinking","thinking":"hm"},{"type":"tool_use","name":"exec"},{"type":"tool_use"},{"type":"tool_use","name":"read","input":[1]},{"type":"text","text":7},{"type":"text","text":"kept"}]}"#,
        );
        assert_eq!(
            pieces(message),
            [
                Piece::ToolUse {
                    block: Block::Position(0),
                    name: "exec".into(),
                    input: "",
                },
                // The nameless block before it still has its position.
                Piece::ToolUse {
                    block: Block::Position(2),
                    name: "read".into(),
                    input: "[1]",
                },
                Piece::Text("kept".into()),
            ]
        );
    }

    #[test]
    fn a_string_is_shown_as_what_it_says_and_other_json_as_it_came() {
        assert_eq!(
            readable(raw(r#""Error: denied\nline two""#)),
            "Error: denied\nline two"
        );
        assert_eq!(
            readable(raw(r#"{"b": 1,  "a": [true]}"#)),
            r#"{"b": 1,  "a": [true]}"#
        );
        assert_eq!(readable(raw("9007199254740993")), "9007199254740993");
    }
}
