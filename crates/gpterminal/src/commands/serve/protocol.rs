//! The frames of the serve protocol, schema version 1.
//!
//! Both directions carry one JSON object per line. A request is an envelope
//! whose `type` says which of its members count; an event likewise. Members
//! that are empty are left out, and a reader treats a member it does not
//! find as empty and one it does not know as absent.
//!
//! The members 3.x defined keep their names, meaning and order. What 4.0
//! adds stands after them in [`Event`] and is marked there; nothing was
//! removed or redefined, which is what lets the schema version stay at 1.

use gpterminal_agent::toolbox::ToolStatus;
use gpterminal_ai::assist::Assessment;
use gpterminal_core::{Failure, Redactor};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const SCHEMA_VERSION: u32 = 1;

/// The `stop_reason` of a turn that ended, including one the model ended
/// before it was finished; `stop_detail` then says why.
pub const STOP_COMPLETE: &str = "complete";
/// Of a prompt that was refused or failed.
pub const STOP_ERROR: &str = "error";
/// Of a prompt that was cancelled.
pub const STOP_CANCELED: &str = "canceled";
/// Of the `done` that answers `shutdown`.
pub const STOP_SHUTDOWN: &str = "shutdown";
/// The `stop_detail` of a turn that used every model call it was allowed
/// while the model was still calling tools. 3.x ended such a turn as
/// `complete` without a word, and its clients know no other stop reason for
/// it.
pub const DETAIL_ROUND_CAP: &str = "round_cap";

/// A frame from the client. `null` counts as absent, as it did for the
/// client libraries 3.x was used with; a member of the wrong type fails the
/// frame.
#[derive(Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Request {
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub request_id: Option<String>,

    pub text: Option<String>,
    pub session: Option<String>,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub effort: Option<String>,
    pub approval_mode: Option<String>,
    pub cwd: Option<String>,
    /// New in 4.0: asks for the model's risk assessment in the approval
    /// requests of this prompt's commands.
    pub risk: Option<bool>,

    pub approval_id: Option<String>,
    pub approved: Option<bool>,
    pub auto_approve: Option<bool>,

    pub key: Option<String>,
    pub value: Option<String>,
}

/// A line that is not a request.
#[derive(Debug, PartialEq)]
pub struct Malformed {
    pub reason: String,
    /// The id the line carried, when it was JSON enough to tell.
    pub request_id: Option<String>,
}

impl Request {
    pub fn parse(line: &str) -> Result<Request, Malformed> {
        let value: Value = serde_json::from_str(line).map_err(|error| Malformed {
            reason: error.to_string(),
            request_id: None,
        })?;
        let request_id = value
            .get("request_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        // An array would otherwise be read as the members in order.
        if !value.is_object() {
            return Err(Malformed {
                reason: "a request is a JSON object".to_owned(),
                request_id,
            });
        }
        serde_json::from_value(value).map_err(|error| Malformed {
            reason: error.to_string(),
            request_id,
        })
    }

    pub fn id(&self) -> &str {
        self.request_id.as_deref().unwrap_or_default()
    }
}

/// The value of a member that names something: `None` when it is absent or
/// blank, without the space around it otherwise.
pub fn named(member: &Option<String>) -> Option<&str> {
    member
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// What the local policy concluded about a command line.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Policy {
    /// `allowed` or `needs_confirm`; a denied command is never asked about.
    pub decision: &'static str,
    pub reasons: Vec<String>,
}

fn is_false(flag: &bool) -> bool {
    !*flag
}

/// A frame to the client.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Event {
    #[serde(rename = "type")]
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub delta: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Of a `log`: `info`, `warn` or `error`. A `log` without it is the
    /// live output of the tool call it names.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub level: Option<&'static str>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The arguments as the model wrote them: JSON text, possibly invalid.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    #[serde(skip_serializing_if = "is_false")]
    pub is_error: bool,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_id: Option<String>,
    /// How an approval is presented: `command` for one text to show,
    /// `file_write` for a path and a diff. `action` says what it is.
    #[serde(rename = "kind", skip_serializing_if = "Option::is_none")]
    pub presentation: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub risk: Option<Assessment>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<&'static str>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<&'static str>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Set on the error after which the server exits.
    #[serde(skip_serializing_if = "is_false")]
    pub fatal: bool,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,

    // The members below are new in 4.0. They stand last so that none of
    // those above changes its place.
    /// Of an `error`: the one next step, when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// Of a `tool_result`: `ok`, `error`, `denied` or `canceled`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<&'static str>,
    /// Of an `approval_request`: `command`, `code`, `file_write`,
    /// `mcp_tool`, `memory` or `private_fetch`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy: Option<Policy>,
    /// Where the command to approve would run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// The paths outside the workspace the policy saw the command reach.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outside_paths: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// The MCP server whose tool is called.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    /// The private host a fetch would reach.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// Why a file write is asked about in every mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sensitive: Option<&'static str>,
    /// What an answer with `auto_approve` would stop asking about. Absent
    /// when such an answer approves this one request only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_approve_scope: Option<String>,
    /// Of a `usage`: how full the model's context window is, in tokens.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_used: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// Of a `done` with the stop reason `complete`: why the turn ended
    /// before the model was finished. `max_tokens`, `context_window`,
    /// `refusal`, `filtered` or `other` when the model stopped,
    /// `round_cap` when the limit on model calls did; absent when it
    /// finished.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_detail: Option<&'static str>,
}

impl Event {
    fn of_type(kind: &'static str) -> Event {
        Event {
            kind,
            ..Event::default()
        }
    }

    /// Ties the event to the request it answers. A request without an id
    /// gets its events without one.
    pub fn for_request(mut self, request_id: &str) -> Event {
        self.request_id = (!request_id.is_empty()).then(|| request_id.to_owned());
        self
    }

    pub fn ready(version: &'static str) -> Event {
        Event {
            schema_version: Some(SCHEMA_VERSION),
            version: Some(version),
            ..Event::of_type("ready")
        }
    }

    /// `session` is the name as the prompt gave it.
    pub fn session_started(session: Option<&str>, version: &'static str) -> Event {
        Event {
            session_id: session.map(str::to_owned),
            version: Some(version),
            ..Event::of_type("session_started")
        }
    }

    pub fn content(delta: String) -> Event {
        Event {
            delta: Some(delta),
            ..Event::of_type("content")
        }
    }

    pub fn thinking(delta: String) -> Event {
        Event {
            delta: Some(delta),
            ..Event::of_type("thinking")
        }
    }

    pub fn tool_call(call_id: String, name: String, arguments: String) -> Event {
        Event {
            call_id: Some(call_id),
            name: Some(name),
            args: (!arguments.is_empty()).then_some(arguments),
            ..Event::of_type("tool_call")
        }
    }

    pub fn tool_result(call_id: String, name: String, result: String, status: ToolStatus) -> Event {
        Event {
            call_id: Some(call_id),
            name: Some(name),
            result: Some(result),
            is_error: status != ToolStatus::Ok,
            status: Some(match status {
                ToolStatus::Ok => "ok",
                ToolStatus::Error => "error",
                ToolStatus::Denied => "denied",
                ToolStatus::Cancelled => "canceled",
            }),
            ..Event::of_type("tool_result")
        }
    }

    pub fn approval_request(approval_id: String) -> Event {
        Event {
            approval_id: Some(approval_id),
            ..Event::of_type("approval_request")
        }
    }

    pub fn usage(input_tokens: u64, output_tokens: u64, cost: Option<f64>) -> Event {
        Event {
            input_tokens: Some(input_tokens),
            output_tokens: Some(output_tokens),
            cost,
            ..Event::of_type("usage")
        }
    }

    pub fn done(stop_reason: &'static str) -> Event {
        Event {
            stop_reason: Some(stop_reason),
            ..Event::of_type("done")
        }
    }

    pub fn error(message: impl Into<String>) -> Event {
        Event {
            message: Some(message.into()),
            ..Event::of_type("error")
        }
    }

    /// The `error` for `failure`: its message with what caused it, and its
    /// hint. Both are masked, since a message repeats what it was given: a
    /// key sent where a name belongs, a URL with a password in it.
    pub fn failure(failure: &Failure, redactor: &Redactor) -> Event {
        let mut message = failure.message().to_owned();
        for cause in failure.causes() {
            message.push_str(": ");
            message.push_str(&cause);
        }
        Event {
            hint: failure
                .hint()
                .map(|hint| redactor.redact(hint).into_owned()),
            ..Event::error(redactor.redact(&message))
        }
    }

    /// Something to show that is neither an answer nor a failure.
    pub fn log(level: &'static str, text: impl Into<String>) -> Event {
        Event {
            level: Some(level),
            text: Some(text.into()),
            ..Event::of_type("log")
        }
    }

    /// A piece of what the tool call `call_id` prints while it runs.
    pub fn tool_output(call_id: String, chunk: String) -> Event {
        Event {
            call_id: Some(call_id),
            text: Some(chunk),
            ..Event::of_type("log")
        }
    }

    pub fn result(data: Value) -> Event {
        Event {
            data: Some(data),
            ..Event::of_type("result")
        }
    }

    pub fn pong() -> Event {
        Event::of_type("pong")
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn line(event: &Event) -> String {
        serde_json::to_string(event).expect("an event serialises")
    }

    #[test]
    fn events_are_written_as_3x_wrote_them() {
        assert_eq!(
            line(&Event::ready("dev")),
            r#"{"type":"ready","schema_version":1,"version":"dev"}"#
        );
        assert_eq!(
            line(&Event::session_started(Some("wire demo"), "dev").for_request("r1")),
            r#"{"type":"session_started","request_id":"r1","session_id":"wire demo","version":"dev"}"#
        );
        assert_eq!(
            line(&Event::content("I will run it.".into()).for_request("r1")),
            r#"{"type":"content","request_id":"r1","delta":"I will run it."}"#
        );
        assert_eq!(
            line(&Event::thinking("final reasoning".into()).for_request("r1")),
            r#"{"type":"thinking","request_id":"r1","delta":"final reasoning"}"#
        );
        assert_eq!(
            line(&Event::done("complete").for_request("r1")),
            r#"{"type":"done","request_id":"r1","stop_reason":"complete"}"#
        );
        assert_eq!(
            line(&Event::error("unknown request type: nonsense").for_request("x")),
            r#"{"type":"error","request_id":"x","message":"unknown request type: nonsense"}"#
        );
        assert_eq!(
            line(&Event::result(json!({"key": "model", "value": "gpt-4o-mini"})).for_request("g1")),
            r#"{"type":"result","request_id":"g1","data":{"key":"model","value":"gpt-4o-mini"}}"#
        );
        assert_eq!(
            line(&Event::pong().for_request("p1")),
            r#"{"type":"pong","request_id":"p1"}"#
        );
    }

    #[test]
    fn an_event_for_a_request_without_an_id_carries_none() {
        assert_eq!(line(&Event::pong().for_request("")), r#"{"type":"pong"}"#);
    }

    #[test]
    fn a_tool_call_and_its_result_keep_their_members_and_gain_the_call_id() {
        let call = Event::tool_call(
            "call_1".into(),
            "run_command".into(),
            r#"{"command": "touch created.txt"}"#.into(),
        )
        .for_request("r1");
        assert_eq!(
            line(&call),
            r#"{"type":"tool_call","request_id":"r1","call_id":"call_1","name":"run_command","args":"{\"command\": \"touch created.txt\"}"}"#
        );
        // 3.x left `args` out when the model sent none.
        let bare = Event::tool_call("call_2".into(), "glob".into(), String::new());
        assert_eq!(
            line(&bare),
            r#"{"type":"tool_call","call_id":"call_2","name":"glob"}"#
        );

        let result = Event::tool_result(
            "call_1".into(),
            "run_command".into(),
            "Command: touch created.txt\nExit code: 0\nOutput:\n(no output)".into(),
            ToolStatus::Ok,
        )
        .for_request("r1");
        assert_eq!(
            line(&result),
            r#"{"type":"tool_result","request_id":"r1","call_id":"call_1","name":"run_command","result":"Command: touch created.txt\nExit code: 0\nOutput:\n(no output)","status":"ok"}"#
        );
    }

    #[test]
    fn a_result_that_is_not_a_success_is_flagged_and_says_which_kind() {
        for (status, name) in [
            (ToolStatus::Error, "error"),
            (ToolStatus::Denied, "denied"),
            (ToolStatus::Cancelled, "canceled"),
        ] {
            let event = Event::tool_result("c".into(), "t".into(), "r".into(), status);
            let json = serde_json::to_value(&event).expect("serialises");
            assert_eq!(json["is_error"], true, "{name}");
            assert_eq!(json["status"], name);
        }
    }

    #[test]
    fn live_output_is_a_log_without_a_level() {
        assert_eq!(
            line(&Event::tool_output("call_1".into(), "building\n".into()).for_request("r1")),
            r#"{"type":"log","request_id":"r1","text":"building\n","call_id":"call_1"}"#
        );
        assert_eq!(
            line(&Event::log("warn", "retrying")),
            r#"{"type":"log","text":"retrying","level":"warn"}"#
        );
    }

    #[test]
    fn a_request_is_read_with_absent_null_and_unknown_members() {
        let request = Request::parse(
            r#"{"type":"prompt","request_id":"r1","text":"hi","session":null,"future":[1,2]}"#,
        )
        .expect("parses");
        assert_eq!(
            request,
            Request {
                kind: Some("prompt".into()),
                request_id: Some("r1".into()),
                text: Some("hi".into()),
                ..Request::default()
            }
        );
        assert_eq!(request.id(), "r1");
        assert_eq!(Request::parse("{}").expect("parses").id(), "");
    }

    #[test]
    fn a_member_of_the_wrong_type_fails_the_frame_and_keeps_its_id() {
        let wrong =
            Request::parse(r#"{"type":"approval_response","request_id":"a1","approved":"yes"}"#)
                .expect_err("a string is not a bool");
        assert_eq!(wrong.request_id.as_deref(), Some("a1"));
        assert!(wrong.reason.contains("invalid type"), "{}", wrong.reason);

        let not_json = Request::parse("{not json}").expect_err("not JSON");
        assert_eq!(not_json.request_id, None);

        let array = Request::parse(r#"["prompt","r1"]"#).expect_err("not an object");
        assert_eq!(array.reason, "a request is a JSON object");
    }

    #[test]
    fn a_blank_name_is_no_name() {
        assert_eq!(named(&None), None);
        assert_eq!(named(&Some("  ".into())), None);
        assert_eq!(named(&Some(" YOLO ".into())), Some("YOLO"));
    }
}
