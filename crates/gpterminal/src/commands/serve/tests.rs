//! The server driven in process, request by request, as far as it goes
//! without a model: the frames, the settings and sessions requests, and
//! every way a prompt is refused before its turn. Turns are driven through
//! the built binary against a mock provider in `tests/it/serve.rs`.

use std::future::Future;
use std::io;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use gpterminal_ai::Message;
use gpterminal_core::paths::CONFIG_DIR_VAR;
use gpterminal_core::session::{
    AgentRun, Conversation as SavedConversation, Session, SessionData, TranscriptMessage,
};
use gpterminal_core::settings::Overrides;
use gpterminal_core::{MapEnv, SessionStore};
use gpterminal_ui::Capture;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::mpsc;

use super::wire::Wire;
use super::{VERSION, serve};
use crate::context::{Ctx, load_settings};
use crate::interrupt::Interrupts;

const KEY: &str = "sk-proj-SECRETabcdefghijklmnopqrstuvwxyz0123456789";

/// A state directory and the invocation that serves from it.
struct Rig {
    home: TempDir,
    ctx: Ctx,
}

impl Rig {
    fn new() -> Rig {
        Rig::with(|env| env)
    }

    fn with(environment: impl FnOnce(MapEnv) -> MapEnv) -> Rig {
        Rig::in_home(tempfile::tempdir().expect("state directory"), environment)
    }

    /// A rig whose config file holds `yaml`.
    fn configured(yaml: &str) -> Rig {
        let home = tempfile::tempdir().expect("state directory");
        std::fs::write(home.path().join("config.yaml"), yaml).expect("write the config");
        Rig::in_home(home, |env| env)
    }

    fn in_home(home: TempDir, environment: impl FnOnce(MapEnv) -> MapEnv) -> Rig {
        let env = environment(MapEnv::new().with(CONFIG_DIR_VAR, home.path().to_string_lossy()));
        let loaded = load_settings(&env, &Overrides::default()).expect("settings load");
        Rig {
            ctx: Ctx::new(
                loaded,
                Arc::new(env),
                Capture::plain().term().clone(),
                Interrupts::new(),
            ),
            home,
        }
    }

    fn sessions(&self) -> SessionStore {
        SessionStore::new(&self.ctx.paths, self.ctx.clock.clone())
    }

    fn save(&self, name: &str, data: SessionData<Message>) {
        self.sessions()
            .save(&mut Session::new(name, data))
            .expect("save the session");
    }

    fn config(&self) -> String {
        std::fs::read_to_string(self.home.path().join("config.yaml")).expect("read the config")
    }
}

fn said(role: &str, text: &str, rig: &Rig) -> TranscriptMessage {
    TranscriptMessage::new(role, text, &rig.ctx.clock)
}

/// A saved agent run with one message.
fn agent_run(objective: &str) -> SessionData<Message> {
    SessionData::Agent(AgentRun {
        objective: objective.into(),
        messages: vec![Message::user(objective)],
        cwd: "/work".into(),
        auto_approve: false,
        completed: false,
        summary: String::new(),
        step_count: 1,
        plan: Vec::new(),
        plan_approved: false,
    })
}

/// The client's end of the connection.
struct Client {
    requests: mpsc::Sender<io::Result<Vec<u8>>>,
    events: mpsc::UnboundedReceiver<Value>,
}

impl Client {
    async fn send(&self, request: Value) {
        self.send_line(&request.to_string()).await;
    }

    async fn send_line(&self, line: &str) {
        self.requests
            .send(Ok(format!("{line}\n").into_bytes()))
            .await
            .expect("the server is reading");
    }

    async fn next(&mut self) -> Value {
        self.events.recv().await.expect("the server sends an event")
    }

    /// Sends `request` and returns the one event that answers it.
    async fn ask(&mut self, request: Value) -> Value {
        self.send(request).await;
        self.next().await
    }

    /// Sends a prompt and returns everything up to and including its `done`.
    async fn prompt(&mut self, request: Value) -> Vec<Value> {
        self.send(request).await;
        let mut events = Vec::new();
        loop {
            let event = self.next().await;
            let done = event["type"] == "done";
            events.push(event);
            if done {
                return events;
            }
        }
    }
}

/// Serves `rig` to `client` until the client lets go of the connection, and
/// returns how the server ended and what it sent after the client stopped
/// reading.
async fn served<F>(
    rig: &Rig,
    client: impl FnOnce(Client) -> F,
) -> (anyhow::Result<ExitCode>, Vec<Value>)
where
    F: Future<Output = mpsc::UnboundedReceiver<Value>>,
{
    let (sent, events) = mpsc::unbounded_channel();
    let wire = Wire::through(move |line| {
        let event = serde_json::from_slice(line).expect("an event is one JSON value");
        sent.send(event).map_err(io::Error::other)
    });
    let (requests, queued) = mpsc::channel(8);
    let session = async {
        tokio::join!(
            serve(&rig.ctx, wire, queued),
            client(Client { requests, events })
        )
    };
    let (ended, mut events) = tokio::time::timeout(Duration::from_secs(60), session)
        .await
        .expect("the session ends");
    let mut rest = Vec::new();
    while let Ok(event) = events.try_recv() {
        rest.push(event);
    }
    (ended, rest)
}

fn succeeded(ended: anyhow::Result<ExitCode>) {
    assert_eq!(ended.expect("the server ends in order"), ExitCode::SUCCESS);
}

#[tokio::test]
async fn ready_comes_first_and_a_ping_is_answered_with_its_id() {
    let rig = Rig::new();
    let (ended, rest) = served(&rig, |mut client| async move {
        assert_eq!(
            client.next().await,
            json!({"type": "ready", "schema_version": 1, "version": VERSION})
        );
        assert_eq!(
            client
                .ask(json!({"type": "ping", "request_id": "p1"}))
                .await,
            json!({"type": "pong", "request_id": "p1"})
        );
        assert_eq!(
            client.ask(json!({"type": "ping"})).await,
            json!({"type": "pong"})
        );
        client.events
    })
    .await;
    succeeded(ended);
    assert_eq!(rest, [] as [Value; 0]);
}

#[tokio::test]
async fn a_line_that_is_no_request_is_an_error_and_blank_lines_are_nothing() {
    let rig = Rig::new();
    let (ended, _) = served(&rig, |mut client| async move {
        client.next().await;
        client.send_line("").await;
        client.send_line("   ").await;
        client.send_line("{not json}").await;
        let invalid = client.next().await;
        assert_eq!(invalid["type"], "error");
        assert_eq!(invalid.get("request_id"), None);
        let message = invalid["message"].as_str().expect("a message");
        assert!(message.starts_with("invalid JSON request: "), "{message}");

        // The line parsed far enough to say which request it was.
        let mistyped = client
            .ask(json!({"type": "config_get", "request_id": "g1", "key": 7}))
            .await;
        assert_eq!(mistyped["type"], "error");
        assert_eq!(mistyped["request_id"], "g1");

        assert_eq!(
            client
                .ask(json!({"type": "nonsense", "request_id": "x"}))
                .await,
            json!({"type": "error", "request_id": "x", "message": "unknown request type: nonsense"})
        );
        assert_eq!(
            client.ask(json!({"request_id": "y"})).await,
            json!({"type": "error", "request_id": "y", "message": "unknown request type: "})
        );
        client.events
    })
    .await;
    succeeded(ended);
}

#[tokio::test]
async fn a_setting_is_read_under_its_registry_name_and_a_secret_masked() {
    let rig = Rig::with(|env| env.with("OPENAI_API_KEY", KEY));
    let (ended, _) = served(&rig, |mut client| async move {
        client.next().await;
        assert_eq!(
            client
                .ask(json!({"type": "config_get", "request_id": "g1", "key": " Model "}))
                .await,
            json!({"type": "result", "request_id": "g1", "data": {"key": "model", "value": "gpt-6.2-sol"}})
        );
        assert_eq!(
            client
                .ask(json!({"type": "config_get", "request_id": "g2", "key": "api_key"}))
                .await["data"],
            json!({"key": "api_key", "value": "sk-p...6789"})
        );
        assert_eq!(
            client
                .ask(json!({"type": "config_get", "request_id": "g3", "key": "anthropic_api_key"}))
                .await["data"]["value"],
            ""
        );
        assert_eq!(
            client
                .ask(json!({"type": "config_get", "request_id": "g4", "key": "nope"}))
                .await,
            json!({
                "type": "error",
                "request_id": "g4",
                "message": "unknown setting \"nope\"",
                "hint": "run `gpterminal config list` to see every setting",
            })
        );
        client.events
    })
    .await;
    succeeded(ended);
}

#[tokio::test]
async fn every_setting_is_listed_with_the_four_members_of_3x() {
    let rig = Rig::with(|env| env.with("GPTERMINAL_EFFORT", "high"));
    let (ended, _) = served(&rig, |mut client| async move {
        client.next().await;
        let listed = client
            .ask(json!({"type": "config_list", "request_id": "l1"}))
            .await;
        assert_eq!(listed["request_id"], "l1");
        let settings = listed["data"].as_array().expect("an array");
        let keys: Vec<&str> = settings
            .iter()
            .map(|setting| setting["key"].as_str().expect("a key"))
            .collect();
        // The eighteen of 3.x, in its order, lead the list.
        let of_3x = [
            "provider",
            "model",
            "temperature",
            "max_tokens",
            "effort",
            "approval_mode",
            "theme",
            "tui",
            "max_tool_rounds",
            "auto_compact",
            "cost_limit",
            "warn_threshold",
            "api_base_url",
            "api_key",
            "anthropic_api_key",
            "gemini_api_key",
            "image_model",
            "image_size",
        ];
        let mut found = keys.iter().filter(|key| of_3x.contains(key));
        assert!(
            of_3x.iter().all(|key| found.next() == Some(key)),
            "{keys:?}"
        );

        let effort = settings
            .iter()
            .find(|setting| setting["key"] == "effort")
            .expect("effort is listed");
        assert_eq!(
            *effort,
            json!({
                "desc": "Reasoning effort",
                "enum": ["none", "minimal", "low", "medium", "high", "max"],
                "key": "effort",
                "secret": false,
                "source": "env:GPTERMINAL_EFFORT",
                "value": "high",
            })
        );
        let api_key = settings
            .iter()
            .find(|setting| setting["key"] == "api_key")
            .expect("api_key is listed");
        assert_eq!(api_key["enum"], Value::Null);
        assert_eq!(api_key["secret"], true);
        assert_eq!(api_key["value"], "");
        client.events
    })
    .await;
    succeeded(ended);
}

#[tokio::test]
async fn a_stored_setting_is_echoed_as_stored_and_in_force_at_once() {
    let rig = Rig::new();
    let (ended, _) = served(&rig, |mut client| async move {
        client.next().await;
        assert_eq!(
            client
                .ask(json!({
                    "type": "config_set", "request_id": "s1",
                    "key": " Approval_Mode ", "value": " YOLO ",
                }))
                .await,
            json!({"type": "result", "request_id": "s1", "data": {"key": "approval_mode", "value": "yolo"}})
        );
        assert_eq!(
            client
                .ask(json!({"type": "config_get", "request_id": "g1", "key": "approval_mode"}))
                .await["data"]["value"],
            "yolo"
        );

        // 3.x sent the secret back as it came.
        let stored = client
            .ask(json!({"type": "config_set", "request_id": "s2", "key": "api_key", "value": KEY}))
            .await;
        assert_eq!(
            stored["data"],
            json!({"key": "api_key", "value": "sk-p...6789"})
        );
        assert!(!stored.to_string().contains("SECRET"));

        assert_eq!(
            client
                .ask(json!({"type": "config_set", "request_id": "s3", "key": "effort", "value": "extreme"}))
                .await,
            json!({
                "type": "error",
                "request_id": "s3",
                "message": "effort must be one of: none, minimal, low, medium, high, max",
            })
        );
        let unknown = client
            .ask(json!({"type": "config_set", "request_id": "s4", "key": "nope", "value": "1"}))
            .await;
        assert_eq!(unknown["message"], "unknown setting \"nope\"");
        client.events
    })
    .await;
    succeeded(ended);
    let config = rig.config();
    assert!(config.contains("approval_mode: yolo"), "{config}");
    assert!(config.contains(KEY), "{config}");
    assert!(!config.contains("extreme"), "{config}");
}

#[tokio::test]
async fn a_stored_setting_that_the_environment_outranks_is_said_to_be() {
    let rig = Rig::with(|env| env.with("GPTERMINAL_MODEL", "from-the-environment"));
    let (ended, _) = served(&rig, |mut client| async move {
        client.next().await;
        let stored = client
            .ask(json!({"type": "config_set", "request_id": "s1", "key": "model", "value": "from-the-file"}))
            .await;
        assert_eq!(
            stored["data"],
            json!({"key": "model", "value": "from-the-file"})
        );
        assert_eq!(
            client.next().await,
            json!({
                "type": "log",
                "request_id": "s1",
                "level": "warn",
                "text": "GPTERMINAL_MODEL is set in the environment and takes precedence over the saved value",
            })
        );
        assert_eq!(
            client
                .ask(json!({"type": "config_get", "request_id": "g1", "key": "model"}))
                .await["data"]["value"],
            "from-the-environment"
        );
        client.events
    })
    .await;
    succeeded(ended);
}

#[tokio::test]
async fn what_the_configuration_ignores_and_where_a_key_would_go_are_logged() {
    let rig = Rig::configured(
        "api_base_url: http://gateway.example.test/v1\n\
         anthropic_api_key: sk-ant-0123456789abcdefghij\n\
         mcp_servers:\n  empty:\n    command: \"\"\n",
    );
    let config = rig.home.path().join("config.yaml");
    let (ended, _) = served(&rig, |mut client| async move {
        client.next().await;
        // 3.x printed this one on standard output, in the protocol's way.
        let ignored = client.next().await;
        assert_eq!(ignored["type"], "log");
        assert_eq!(ignored["level"], "warn");
        assert_eq!(ignored.get("request_id"), None);
        let text = ignored["text"].as_str().expect("text");
        assert!(text.contains("mcp_servers.empty: "), "{text}");
        assert!(text.ends_with(" (ignored)"), "{text}");

        assert_eq!(
            client
                .ask(json!({"type": "config_set", "request_id": "s1", "key": "provider", "value": "anthropic"}))
                .await["data"],
            json!({"key": "provider", "value": "anthropic"})
        );
        assert_eq!(
            client.next().await,
            json!({
                "type": "log", "request_id": "s1", "level": "warn",
                "text": "anthropic requests, with the Anthropic key, will go to \
                         http://gateway.example.test because api_base_url points there; \
                         set anthropic_base_url to send them elsewhere",
            })
        );

        // A reading that finds something new says so, and only that.
        std::fs::write(
            &config,
            "provider: anthropic\n\
             api_base_url: http://gateway.example.test/v1\n\
             anthropic_api_key: sk-ant-0123456789abcdefghij\n\
             mcp_servers:\n  empty:\n    command: \"\"\n  other:\n    command: \"\"\n",
        )
        .expect("write the config");
        client
            .ask(json!({"type": "config_set", "request_id": "s2", "key": "anthropic_base_url", "value": "https://claude.gateway.example.test"}))
            .await;
        let found = client.next().await;
        assert_eq!(found["request_id"], "s2");
        assert!(
            found["text"]
                .as_str()
                .expect("text")
                .contains("mcp_servers.other: "),
            "{found}"
        );
        assert_eq!(
            client
                .ask(json!({"type": "ping", "request_id": "p1"}))
                .await["type"],
            "pong"
        );
        client.events
    })
    .await;
    succeeded(ended);
}

#[cfg(unix)]
#[tokio::test]
async fn a_directory_that_cannot_be_entered_is_no_cwd() {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;

    let rig = Rig::new();
    let locked = rig.home.path().join("locked");
    std::fs::create_dir(&locked).expect("create the directory");
    std::fs::set_permissions(&locked, Permissions::from_mode(0o000)).expect("lock it");
    let unlock = || std::fs::set_permissions(&locked, Permissions::from_mode(0o755));
    // A user whom no permission stops (root) enters it all the same.
    if std::fs::metadata(locked.join(".")).is_ok() {
        unlock().expect("unlock it");
        return;
    }

    let cwd = locked.clone();
    let (ended, _) = served(&rig, |mut client| async move {
        client.next().await;
        let events = client
            .prompt(json!({
                "type": "prompt", "request_id": "r1", "text": "hi",
                "cwd": cwd, "approval_mode": "yolo",
            }))
            .await;
        assert_eq!(events.len(), 2, "{events:?}");
        let message = events[0]["message"].as_str().expect("a message");
        assert!(
            message.starts_with(&format!("cwd: {}: ", cwd.display())),
            "{message}"
        );
        assert!(message.contains("ermission denied"), "{message}");
        assert_eq!(events[1]["stop_reason"], "error");
        client.events
    })
    .await;
    unlock().expect("unlock it");
    succeeded(ended);
}

#[tokio::test]
async fn sessions_are_listed_newest_first_with_what_they_hold() {
    let rig = Rig::new();
    let long = "x".repeat(120);
    rig.save(
        "first chat",
        SessionData::Chat(SavedConversation {
            transcript: vec![said("user", "hello", &rig), said("assistant", &long, &rig)],
            history: vec![Message::user("hello"), Message::assistant(long.as_str())],
        }),
    );
    rig.save("a run", agent_run("tidy the repository"));
    let sessions_dir = rig.home.path().join("sessions");
    std::fs::write(sessions_dir.join("broken.json"), "{").expect("write");

    let (ended, _) = served(&rig, |mut client| async move {
        client.next().await;
        let unreadable = client
            .ask(json!({"type": "sessions_list", "request_id": "s1"}))
            .await;
        assert_eq!(unreadable["type"], "log");
        assert_eq!(unreadable["level"], "warn");
        assert_eq!(unreadable["request_id"], "s1");
        let text = unreadable["text"].as_str().expect("text");
        assert!(
            text.starts_with("the session file broken.json cannot be read: "),
            "{text}"
        );

        let listed = client.next().await;
        assert_eq!(listed["type"], "result");
        let sessions = listed["data"].as_array().expect("an array");
        assert_eq!(sessions.len(), 2);
        let run = &sessions[0];
        assert_eq!(run["name"], "a_run");
        assert_eq!(run["kind"], "agent");
        assert_eq!(run["messages"], 1);
        assert_eq!(run["preview"], "tidy the repository");
        let chat = &sessions[1];
        assert_eq!(chat["name"], "first_chat");
        assert_eq!(chat["kind"], "chat");
        assert_eq!(chat["messages"], 2);
        assert_eq!(chat["preview"], format!("{}...", "x".repeat(90)));
        let updated = chat["updated_at"].as_str().expect("a time");
        // RFC 3339 to the second, as 3.x wrote it.
        assert_eq!(updated.len(), "2026-12-09T08:18:23Z".len(), "{updated}");
        assert!(updated.ends_with('Z'));
        client.events
    })
    .await;
    succeeded(ended);
}

#[tokio::test]
async fn no_sessions_is_an_empty_list() {
    let rig = Rig::new();
    let (ended, _) = served(&rig, |mut client| async move {
        client.next().await;
        assert_eq!(
            client
                .ask(json!({"type": "sessions_list", "request_id": "s1"}))
                .await,
            json!({"type": "result", "request_id": "s1", "data": []})
        );
        client.events
    })
    .await;
    succeeded(ended);
}

#[tokio::test]
async fn a_session_is_resumed_only_when_it_is_a_conversation() {
    let rig = Rig::new();
    rig.save(
        "wire demo",
        SessionData::Code(SavedConversation {
            transcript: vec![
                said("user", "cmd please", &rig),
                said("assistant", "Done.", &rig),
            ],
            history: vec![Message::user("cmd please"), Message::assistant("Done.")],
        }),
    );
    rig.save("a run", agent_run("tidy the repository"));
    let home = rig.home.path().to_string_lossy().into_owned();

    let (ended, _) = served(&rig, |mut client| async move {
        client.next().await;
        assert_eq!(
            client
                .ask(json!({"type": "session_resume", "request_id": "s1", "session": "wire demo"}))
                .await,
            json!({
                "type": "result",
                "request_id": "s1",
                "data": {"kind": "code", "messages": 2, "session": "wire demo"},
            })
        );
        assert_eq!(
            client
                .ask(json!({"type": "session_resume", "request_id": "s2"}))
                .await,
            json!({"type": "error", "request_id": "s2", "message": "session name required"})
        );
        let missing = client
            .ask(json!({"type": "session_resume", "request_id": "s3", "session": "never saved"}))
            .await;
        assert_eq!(missing["message"], "session \"never_saved\" not found");
        // 3.x answered with the path of the file it could not open.
        assert!(!missing.to_string().contains(&home), "{missing}");

        let run = client
            .ask(json!({"type": "session_resume", "request_id": "s4", "session": "a run"}))
            .await;
        assert_eq!(run["type"], "error");
        assert_eq!(
            run["message"],
            "session \"a_run\" is of kind `agent` and cannot be continued as a conversation"
        );
        assert_eq!(
            run["hint"],
            "`gpterminal resume a_run` continues a session as what it is"
        );
        client.events
    })
    .await;
    succeeded(ended);
}

#[tokio::test]
async fn an_answer_to_no_question_is_an_error_and_a_cancel_of_nothing_is_not() {
    let rig = Rig::new();
    let (ended, _) = served(&rig, |mut client| async move {
        client.next().await;
        assert_eq!(
            client
                .ask(json!({"type": "approval_response", "approval_id": "nope", "approved": true}))
                .await,
            json!({"type": "error", "message": "no pending approval nope"})
        );
        assert_eq!(
            client
                .ask(json!({
                    "type": "approval_response", "request_id": "a1",
                    "approval_id": "approval_1", "approved": true,
                }))
                .await,
            json!({"type": "error", "request_id": "a1", "message": "no pending approval approval_1"})
        );

        // Without an id a cancel of nothing is silent, as it always was:
        // the pong is the next event.
        client.send(json!({"type": "cancel"})).await;
        assert_eq!(
            client
                .ask(json!({"type": "ping", "request_id": "p1"}))
                .await["type"],
            "pong"
        );
        assert_eq!(
            client
                .ask(json!({"type": "cancel", "request_id": "c1"}))
                .await,
            json!({"type": "result", "request_id": "c1", "data": {"canceled": false}})
        );
        assert_eq!(
            client
                .ask(json!({"type": "session_close", "request_id": "c2", "session": "work"}))
                .await,
            json!({"type": "result", "request_id": "c2", "data": {"closed": false, "session": "work"}})
        );
        // Only a session has a conversation to close.
        assert_eq!(
            client
                .ask(json!({"type": "session_close", "request_id": "c3"}))
                .await,
            json!({"type": "error", "request_id": "c3", "message": "session name required"})
        );
        client.events
    })
    .await;
    succeeded(ended);
}

#[tokio::test]
async fn a_prompt_that_cannot_run_ends_with_an_error_and_a_done() {
    let rig = Rig::with(|env| env.with("OPENAI_API_KEY", KEY));
    rig.save("a run", agent_run("tidy the repository"));
    let before = std::fs::read(rig.home.path().join("sessions").join("a_run.json")).expect("read");
    let a_file = rig.home.path().join("config-note.txt");
    std::fs::write(&a_file, "not a directory").expect("write");

    let (ended, _) = served(&rig, |mut client| async move {
        client.next().await;
        let refusals = [
            (json!({"text": ""}), "the prompt has no text".to_owned()),
            (json!({"text": " \n"}), "the prompt has no text".to_owned()),
            (json!({}), "the prompt has no text".to_owned()),
            (
                json!({"text": "hi", "provider": "nonsense"}),
                "provider must be one of: openai, anthropic, gemini, openclaw".to_owned(),
            ),
            (
                json!({"text": "hi", "effort": "extreme"}),
                "effort must be one of: none, minimal, low, medium, high, max".to_owned(),
            ),
            (
                json!({"text": "hi", "approval_mode": "paln"}),
                "approval_mode must be one of: plan, default, auto-edit, yolo".to_owned(),
            ),
            (
                json!({"text": "hi", "cwd": a_file}),
                format!("cwd: {} is not a directory", a_file.display()),
            ),
            (
                json!({"text": "hi", "session": "a run"}),
                "session \"a_run\" is an agent session, not a code session".to_owned(),
            ),
            (
                json!({"text": "hi", "session": "///"}),
                "session name cannot be empty".to_owned(),
            ),
        ];
        for (number, (members, message)) in refusals.into_iter().enumerate() {
            let id = format!("r{number}");
            let mut request = members;
            request["type"] = json!("prompt");
            request["request_id"] = json!(id);
            let events = client.prompt(request).await;
            assert_eq!(events.len(), 2, "{events:?}");
            assert_eq!(events[0]["type"], "error");
            assert_eq!(events[0]["request_id"], id.as_str());
            assert_eq!(events[0]["message"], message.as_str());
            assert_eq!(
                events[1],
                json!({"type": "done", "request_id": id, "stop_reason": "error"})
            );
        }

        let missing = client
            .prompt(
                json!({"type": "prompt", "request_id": "c1", "text": "hi", "cwd": "no/such/dir"}),
            )
            .await;
        let message = missing[0]["message"].as_str().expect("a message");
        assert!(message.starts_with("cwd: "), "{message}");
        assert_eq!(missing[1]["stop_reason"], "error");
        client.events
    })
    .await;
    succeeded(ended);
    let after = std::fs::read(rig.home.path().join("sessions").join("a_run.json")).expect("read");
    assert_eq!(before, after, "the agent run was not touched");
}

#[tokio::test]
async fn a_prompt_for_a_provider_without_a_credential_fails_before_it_starts() {
    let rig = Rig::new();
    let (ended, _) = served(&rig, |mut client| async move {
        client.next().await;
        let events = client
            .prompt(json!({"type": "prompt", "request_id": "r1", "text": "hi"}))
            .await;
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[0]["type"], "error");
        assert_eq!(events[0]["request_id"], "r1");
        assert!(events[0]["hint"].is_string(), "{}", events[0]);
        assert_eq!(events[1]["stop_reason"], "error");

        // The connection is free again, and so is the name of the session.
        let listed = client
            .ask(json!({"type": "models_list", "request_id": "m1"}))
            .await;
        assert_eq!(listed["type"], "error");
        assert_eq!(listed["request_id"], "m1");
        assert_eq!(listed["message"], events[0]["message"]);
        client.events
    })
    .await;
    succeeded(ended);
}

#[tokio::test]
async fn shutdown_sends_its_done_last_and_the_server_ends_in_order() {
    let rig = Rig::new();
    let (ended, rest) = served(&rig, |mut client| async move {
        client.next().await;
        client
            .send(json!({"type": "shutdown", "request_id": "q"}))
            .await;
        // Nothing sent after the shutdown is read.
        let _ = client
            .requests
            .send(Ok(b"{\"type\":\"ping\"}\n".to_vec()))
            .await;
        client.events
    })
    .await;
    succeeded(ended);
    assert_eq!(
        rest,
        [json!({"type": "done", "request_id": "q", "stop_reason": "shutdown"})]
    );
}

#[tokio::test]
async fn input_that_cannot_be_read_is_a_fatal_error() {
    let rig = Rig::new();
    let (ended, rest) = served(&rig, |mut client| async move {
        client.next().await;
        client
            .requests
            .send(Err(io::Error::other("the pipe broke")))
            .await
            .expect("the server is reading");
        client.events
    })
    .await;
    let failure = crate::report::failure_of(ended.expect_err("the server fails"));
    assert_eq!(
        failure.message(),
        "cannot read requests from standard input"
    );
    assert_eq!(failure.causes(), ["the pipe broke"]);
    assert_eq!(
        rest,
        [
            json!({"type": "error", "message": "cannot read requests: the pipe broke", "fatal": true})
        ]
    );
}

#[tokio::test]
async fn a_client_that_closes_its_end_of_the_output_ends_the_server() {
    let rig = Rig::new();
    let wire = Wire::through(|_| Err(io::Error::from(io::ErrorKind::BrokenPipe)));
    // The sender stays open: it is the failed write that ends the server.
    let (_requests, queued) = mpsc::channel(1);
    let ended = tokio::time::timeout(Duration::from_secs(60), serve(&rig.ctx, wire, queued))
        .await
        .expect("the server ends");
    succeeded(ended);
}

#[tokio::test]
async fn an_interrupted_server_winds_down() {
    let rig = Rig::new();
    let interrupts = rig.ctx.interrupts.clone();
    let (ended, _) = served(&rig, |mut client| async move {
        client.next().await;
        interrupts.deliver(gpterminal_exec::Termination::Terminate);
        // The connection is still open when the server ends.
        let Client {
            requests,
            mut events,
        } = client;
        while events.recv().await.is_some() {}
        drop(requests);
        events
    })
    .await;
    succeeded(ended);
}
