//! The registry against a scripted server process.
//!
//! The server is this test binary started again: `scripted_server` acts on a
//! script in an environment variable, so the tests need no interpreter and
//! run the same on every platform. The harness of that second process prints
//! its own `running 1 test` to stdout before the server says anything, so
//! every test here also has the client read past a line that is no message.
//!
//! A server records what it receives in a directory of its own, and holds a
//! lock on a file there for as long as it lives: the lock coming free is how
//! a test sees that the process is gone.

mod scripted;

use std::collections::BTreeMap;
use std::fs::File;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpterminal_core::settings::{McpServer, Overrides};
use gpterminal_core::{MapEnv, Paths, Redactor, Settings};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use self::scripted::{SCRIPT, open_lock};
use super::server::Limits;
use super::{Registry, ServerState};
use crate::ports::{McpFailure, McpTool, McpTools};

/// How long a test waits for a process to go away before it calls that a
/// failure. Nothing waits this long when the code is right.
const PATIENCE: Duration = Duration::from_secs(30);

struct Rig {
    dir: tempfile::TempDir,
}

impl Rig {
    fn new() -> Rig {
        Rig {
            dir: tempfile::tempdir().expect("temp dir"),
        }
    }

    fn state(&self, server: &str) -> PathBuf {
        self.dir.path().join(server)
    }

    /// The configuration entry of a server that follows `script`.
    fn server(&self, name: &str, mut script: Value) -> (String, McpServer) {
        let state = self.state(name);
        std::fs::create_dir_all(&state).expect("state dir");
        script["dir"] = json!(state);
        let exe = std::env::current_exe().expect("path of the test binary");
        let spec = McpServer {
            command: exe.to_str().expect("a UTF-8 path").to_owned(),
            args: ["--exact", "mcp::tests::scripted_server", "--nocapture"]
                .map(str::to_owned)
                .to_vec(),
            env: BTreeMap::from([(SCRIPT.to_owned(), script.to_string())]),
            timeout: None,
        };
        (name.to_owned(), spec)
    }

    async fn start(&self, servers: Vec<(String, McpServer)>) -> Registry {
        self.start_with(servers, &[], Limits::DEFAULT, Redactor::new())
            .await
    }

    async fn start_with(
        &self,
        servers: Vec<(String, McpServer)>,
        allowlist: &[&str],
        limits: Limits,
        redactor: Redactor,
    ) -> Registry {
        let allowlist: Vec<String> = allowlist.iter().map(|entry| (*entry).to_owned()).collect();
        Registry::start_servers(
            &servers.into_iter().collect(),
            &allowlist,
            &self.dir.path().join("logs"),
            &redactor,
            limits,
            &CancellationToken::new(),
        )
        .await
    }

    /// Every message the server has read, over all its starts.
    fn received(&self, server: &str) -> Vec<Value> {
        let text = std::fs::read_to_string(self.state(server).join("received")).unwrap_or_default();
        text.lines()
            .map(|line| serde_json::from_str(line).expect("a recorded message"))
            .collect()
    }

    fn methods(&self, server: &str) -> Vec<String> {
        self.received(server)
            .iter()
            .filter_map(|message| message["method"].as_str().map(str::to_owned))
            .collect()
    }

    /// The parameters of every `tools/call` the server has read.
    fn calls(&self, server: &str) -> Vec<Value> {
        self.received(server)
            .into_iter()
            .filter(|message| message["method"] == "tools/call")
            .map(|message| message["params"].clone())
            .collect()
    }

    fn starts(&self, server: &str) -> usize {
        std::fs::read_to_string(self.state(server).join("starts"))
            .unwrap_or_default()
            .lines()
            .count()
    }

    /// Returns once no process of the server is alive.
    async fn gone(&self, server: &str) {
        self.unlocked(server, "alive", "the server is still running")
            .await;
    }

    /// Returns once the server has reached the step that opens its gate.
    async fn gate_open(&self, server: &str) {
        self.unlocked(server, "gate", "the server never opened its gate")
            .await;
    }

    async fn unlocked(&self, server: &str, file: &str, otherwise: &str) {
        let path = self.state(server).join(file);
        let waiting = tokio::task::spawn_blocking(move || {
            let file: File = open_lock(&path);
            file.lock().expect("lock");
        });
        tokio::time::timeout(PATIENCE, waiting)
            .await
            .unwrap_or_else(|_| panic!("{otherwise}"))
            .expect("the waiting thread");
    }

    fn log(&self, server: &str) -> String {
        let path = self
            .dir
            .path()
            .join("logs")
            .join(format!("mcp-{server}.log"));
        std::fs::read_to_string(path).unwrap_or_default()
    }
}

fn tool(name: &str) -> Value {
    json!({"name": name, "description": format!("Runs {name}"), "inputSchema": {"type": "object", "properties": {}}})
}

fn read_only_tool(name: &str) -> Value {
    let mut tool = tool(name);
    tool["annotations"] = json!({"readOnlyHint": true});
    tool
}

fn names(registry: &Registry) -> Vec<String> {
    registry.tools().into_iter().map(|tool| tool.name).collect()
}

async fn call(registry: &Registry, name: &str, arguments: Value) -> Result<String, McpFailure> {
    registry
        .call(name, arguments, &CancellationToken::new())
        .await
}

fn down_reason(registry: &Registry, server: &str) -> String {
    let status = registry
        .servers()
        .into_iter()
        .find(|status| status.name == server)
        .expect("the server is listed");
    match status.state {
        ServerState::Down { reason } => reason,
        ServerState::Running => panic!("{server} is running"),
    }
}

/// Not a test of its own: the body of the scripted server processes.
#[test]
fn scripted_server() {
    if let Ok(script) = std::env::var(SCRIPT) {
        scripted::serve(&script);
    }
}

#[tokio::test]
async fn the_handshake_the_listing_and_a_call_go_over_the_wire_as_the_protocol_says() {
    let rig = Rig::new();
    let registry = rig
        .start(vec![rig.server("notes", json!({"tools": [tool("add")]}))])
        .await;

    let answer = call(&registry, "add", json!({"text": "milk", "count": 2})).await;
    assert_eq!(answer, Ok(r#"{"count":2,"text":"milk"}"#.to_owned()));
    let without_arguments = call(&registry, "add", Value::Null).await;
    assert_eq!(without_arguments, Ok("{}".to_owned()));

    assert_eq!(
        rig.received("notes"),
        vec![
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "gpterminal", "version": "4.0.0"},
            }}),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {
                "name": "add", "arguments": {"text": "milk", "count": 2},
            }}),
            json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {
                "name": "add", "arguments": {},
            }}),
        ]
    );
    registry.shutdown().await;
}

#[tokio::test]
async fn tools_are_offered_in_server_then_listing_order_with_their_read_only_mark() {
    let rig = Rig::new();
    // Given out of order: the registry sorts servers by name.
    let registry = rig
        .start(vec![
            rig.server("zeta", json!({"tools": [tool("zip"), tool("archive")]})),
            rig.server(
                "alpha",
                json!({"tools": [read_only_tool("lookup"), tool("store")]}),
            ),
        ])
        .await;

    assert_eq!(
        registry.tools(),
        vec![
            McpTool {
                name: "lookup".into(),
                description: "Runs lookup".into(),
                parameters: json!({"type": "object", "properties": {}}),
                server: "alpha".into(),
                read_only: true,
            },
            McpTool {
                name: "store".into(),
                description: "Runs store".into(),
                parameters: json!({"type": "object", "properties": {}}),
                server: "alpha".into(),
                read_only: false,
            },
            McpTool {
                name: "zip".into(),
                description: "Runs zip".into(),
                parameters: json!({"type": "object", "properties": {}}),
                server: "zeta".into(),
                read_only: false,
            },
            McpTool {
                name: "archive".into(),
                description: "Runs archive".into(),
                parameters: json!({"type": "object", "properties": {}}),
                server: "zeta".into(),
                read_only: false,
            },
        ]
    );
    let statuses = registry.servers();
    assert_eq!(statuses.len(), 2);
    assert_eq!(statuses[0].name, "alpha");
    assert_eq!(statuses[0].state, ServerState::Running);
    assert_eq!(statuses[0].tools, ["lookup", "store"]);
    assert_eq!(
        statuses[0].log,
        Some(rig.dir.path().join("logs").join("mcp-alpha.log"))
    );
    assert_eq!(statuses[1].name, "zeta");
    assert_eq!(statuses[1].tools, ["zip", "archive"]);
    registry.shutdown().await;
}

#[tokio::test]
async fn servers_start_side_by_side() {
    let rig = Rig::new();
    // Each server answers `initialize` only once the other one is up too.
    // Started one after the other, the first would wait out its limit.
    let (left_up, right_up) = (
        rig.dir.path().join("left-up"),
        rig.dir.path().join("right-up"),
    );
    let registry = rig
        .start(vec![
            rig.server(
                "left",
                json!({"tools": [tool("l")], "announce": left_up, "wait_for": right_up}),
            ),
            rig.server(
                "right",
                json!({"tools": [tool("r")], "announce": right_up, "wait_for": left_up}),
            ),
        ])
        .await;
    assert_eq!(names(&registry), ["l", "r"]);
    registry.shutdown().await;
}

#[tokio::test]
async fn a_tool_list_sent_in_pages_is_read_to_its_end() {
    let rig = Rig::new();
    let tools: Vec<Value> = ["a", "b", "c", "d", "e"].into_iter().map(tool).collect();
    let registry = rig
        .start(vec![
            rig.server("paged", json!({"tools": tools, "page": 2})),
        ])
        .await;

    assert_eq!(names(&registry), ["a", "b", "c", "d", "e"]);
    let listings: Vec<Value> = rig
        .received("paged")
        .into_iter()
        .filter(|message| message["method"] == "tools/list")
        .map(|message| message.get("params").cloned().unwrap_or(Value::Null))
        .collect();
    assert_eq!(
        listings,
        [Value::Null, json!({"cursor": "2"}), json!({"cursor": "4"})]
    );
    registry.shutdown().await;
}

#[tokio::test]
async fn a_server_that_repeats_its_cursor_is_not_asked_forever() {
    let rig = Rig::new();
    let registry = rig
        .start(vec![rig.server(
            "looping",
            json!({"tools": [tool("only")], "stuck_cursor": true}),
        )])
        .await;

    assert_eq!(
        registry.servers()[0].state,
        ServerState::Running,
        "{:?}",
        registry.servers()
    );
    let listings = rig
        .methods("looping")
        .iter()
        .filter(|method| *method == "tools/list")
        .count();
    assert_eq!(listings, 2);
    registry.shutdown().await;
}

#[tokio::test]
async fn lines_and_notifications_between_a_request_and_its_answer_disturb_nothing() {
    let rig = Rig::new();
    // `noise` puts a log line and a notification in front of every answer,
    // the one to `initialize` included.
    let registry = rig
        .start(vec![rig.server(
            "chatty",
            json!({
                "preamble": ["Listening on stdio", "{\"not\": \"a message\"", "[1, 2]"],
                "noise": true,
                "tools": [tool("say")],
            }),
        )])
        .await;

    assert_eq!(names(&registry), ["say"]);
    assert_eq!(
        call(&registry, "say", json!({"word": "hi"})).await,
        Ok(r#"{"word":"hi"}"#.to_owned())
    );
    registry.shutdown().await;
    let log = rig.log("chatty");
    assert!(log.contains("[stdout] Listening on stdio\n"), "{log}");
    assert!(log.contains("[stdout] {\"not\": \"a message\"\n"), "{log}");
    assert!(log.contains("[stdout] [1, 2]\n"), "{log}");
    assert!(log.contains("[stdout] about to answer\n"), "{log}");
}

#[tokio::test]
async fn requests_from_the_server_are_answered_while_a_call_waits() {
    let rig = Rig::new();
    let registry = rig
        .start(vec![rig.server(
            "asking",
            json!({
                "tools": [tool("ping_back"), tool("ask_roots")],
                "calls": {
                    "ping_back": [{"request": "ping"}, {"answer_last": true}],
                    "ask_roots": [{"request": "roots/list"}, {"answer_last": true}],
                },
            }),
        )])
        .await;

    let pong: Value =
        serde_json::from_str(&call(&registry, "ping_back", json!({})).await.unwrap()).unwrap();
    assert_eq!(pong, json!({"jsonrpc": "2.0", "id": "srv-1", "result": {}}));

    let refusal: Value =
        serde_json::from_str(&call(&registry, "ask_roots", json!({})).await.unwrap()).unwrap();
    assert_eq!(
        refusal,
        json!({"jsonrpc": "2.0", "id": "srv-1", "error": {"code": -32601, "message": "Method not found: roots/list"}})
    );
    registry.shutdown().await;
}

#[tokio::test]
async fn answers_that_arrive_out_of_order_reach_the_calls_they_belong_to() {
    let rig = Rig::new();
    let registry = rig
        .start(vec![rig.server(
            "slow",
            json!({
                "tools": [tool("first"), tool("second")],
                "calls": {"first": [{"hold": true}], "second": [{"echo": true}, {"release": true}]},
            }),
        )])
        .await;

    // The server answers the second call before the first.
    let (first, second) = tokio::join!(
        call(&registry, "first", json!({"n": 1})),
        call(&registry, "second", json!({"n": 2})),
    );
    assert_eq!(first, Ok(r#"{"n":1}"#.to_owned()));
    assert_eq!(second, Ok(r#"{"n":2}"#.to_owned()));
    registry.shutdown().await;
}

#[tokio::test]
async fn a_tool_that_reports_failure_is_called_once_and_its_server_is_left_alone() {
    let rig = Rig::new();
    let registry = rig
        .start(vec![rig.server(
            "tracker",
            json!({
                "tools": [tool("create_issue"), tool("explode")],
                "calls": {
                    "create_issue": [{"answer": {"content": [{"type": "text", "text": "no such project"}], "isError": true}}],
                    "explode": [{"error": {"code": -32602, "message": "Unknown tool: explode"}}],
                },
            }),
        )])
        .await;

    assert_eq!(
        call(&registry, "create_issue", json!({"title": "x"})).await,
        Err(McpFailure::Tool("no such project".into()))
    );
    assert_eq!(
        call(&registry, "explode", json!({})).await,
        Err(McpFailure::Tool(
            "Unknown tool: explode (code -32602)".into()
        ))
    );
    assert_eq!(rig.starts("tracker"), 1);
    assert_eq!(rig.calls("tracker").len(), 2);
    assert_eq!(registry.servers()[0].state, ServerState::Running);
    registry.shutdown().await;
}

#[tokio::test]
async fn a_server_lost_during_a_call_is_restarted_but_a_changing_call_is_not_repeated() {
    let rig = Rig::new();
    let notices = Arc::new(Mutex::new(Vec::new()));
    let seen = notices.clone();
    let registry = rig
        .start(vec![rig.server(
            "fragile",
            json!({
                "tools": [tool("write"), tool("echo")],
                "calls": {"write": [{"exit": 3}]},
            }),
        )])
        .await
        .with_notices(move |text| seen.lock().unwrap().push(text.to_owned()));

    let failure = call(&registry, "write", json!({"path": "a"}))
        .await
        .unwrap_err();
    assert_eq!(
        failure,
        McpFailure::Transport(
            "MCP server `fragile` stopped during the call (the server exited with status 3). It \
             is running again, but the call was not repeated: it may already have taken effect."
                .into()
        )
    );
    assert_eq!(
        *notices.lock().unwrap(),
        ["MCP server `fragile` stopped (the server exited with status 3) and was restarted"]
    );
    assert_eq!(rig.starts("fragile"), 2);
    assert_eq!(
        rig.calls("fragile"),
        [json!({"name": "write", "arguments": {"path": "a"}})]
    );

    // The new process serves the next call without another handshake.
    assert_eq!(
        call(&registry, "echo", json!({"n": 1})).await,
        Ok(r#"{"n":1}"#.to_owned())
    );
    assert_eq!(rig.starts("fragile"), 2);
    assert_eq!(
        rig.methods("fragile"),
        [
            "initialize",
            "notifications/initialized",
            "tools/list",
            "tools/call",
            "initialize",
            "notifications/initialized",
            "tools/call",
        ]
    );
    registry.shutdown().await;
}

#[tokio::test]
async fn a_read_only_call_is_sent_again_after_the_restart() {
    let rig = Rig::new();
    let registry = rig
        .start(vec![rig.server(
            "fragile",
            json!({
                "tools": [read_only_tool("lookup")],
                // The first process dies on the call; the second answers it.
                "calls": {"lookup": [{"exit": 3, "on_start": 1}, {"echo": true}]},
            }),
        )])
        .await;

    assert_eq!(
        call(&registry, "lookup", json!({"key": "k"})).await,
        Ok(r#"{"key":"k"}"#.to_owned())
    );
    assert_eq!(rig.starts("fragile"), 2);
    assert_eq!(rig.calls("fragile").len(), 2);
    registry.shutdown().await;
}

#[tokio::test]
async fn a_read_only_call_that_loses_the_server_twice_gives_up() {
    let rig = Rig::new();
    let registry = rig
        .start(vec![rig.server(
            "doomed",
            json!({"tools": [read_only_tool("lookup")], "calls": {"lookup": [{"exit": 3}]}}),
        )])
        .await;

    assert_eq!(
        call(&registry, "lookup", json!({})).await,
        Err(McpFailure::Transport(
            "MCP server `doomed` stopped again right after a restart: the server exited with \
             status 3"
                .into()
        ))
    );
    // One restart for the call, and no third process.
    assert_eq!(rig.starts("doomed"), 2);
    registry.shutdown().await;
}

#[tokio::test]
async fn a_call_to_a_server_that_died_while_idle_is_sent_once_to_a_new_process() {
    let rig = Rig::new();
    let registry = rig
        .start(vec![rig.server(
            "napping",
            json!({
                "tools": [tool("last_words"), tool("write")],
                "calls": {"last_words": [{"text": "bye"}, {"exit": 0}]},
            }),
        )])
        .await;

    assert_eq!(
        call(&registry, "last_words", json!({})).await,
        Ok("bye".to_owned())
    );
    // Until the client has read the end of the server's output, a call could
    // still be written into the pipe of the dying process.
    let noticed = async {
        while registry.servers()[0].state == ServerState::Running {
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(PATIENCE, noticed)
        .await
        .expect("the client notices that the server is gone");
    assert_eq!(
        registry.servers()[0].state,
        ServerState::Down {
            reason: "the server exited with status 0".into()
        }
    );

    // Nothing of this call reached the dead process, so sending it to the
    // new one is the first time it is sent, read-only or not.
    assert_eq!(
        call(&registry, "write", json!({"n": 1})).await,
        Ok(r#"{"n":1}"#.to_owned())
    );
    assert_eq!(rig.starts("napping"), 2);
    assert_eq!(
        rig.calls("napping"),
        [
            json!({"name": "last_words", "arguments": {}}),
            json!({"name": "write", "arguments": {"n": 1}}),
        ]
    );
    registry.shutdown().await;
}

#[tokio::test]
async fn a_server_that_cannot_be_restarted_is_down_for_the_session() {
    let rig = Rig::new();
    let registry = rig
        .start(vec![rig.server(
            "brittle",
            json!({
                "tools": [tool("write")],
                "calls": {"write": [{"exit": 3}]},
                "exit_on_start": {"start": 2, "code": 9},
            }),
        )])
        .await;

    let expected = "MCP server `brittle` is not running: the server exited with status 3, and it \
                    could not be restarted: the server exited with status 9 before it was ready";
    assert_eq!(
        call(&registry, "write", json!({})).await,
        Err(McpFailure::Transport(expected.into()))
    );
    assert_eq!(rig.starts("brittle"), 2);

    // Later calls are told the same and start nothing.
    assert_eq!(
        call(&registry, "write", json!({})).await,
        Err(McpFailure::Transport(expected.into()))
    );
    assert_eq!(rig.starts("brittle"), 2);
    assert_eq!(
        down_reason(&registry, "brittle"),
        "the server exited with status 3, and it could not be restarted: the server exited with \
         status 9 before it was ready"
    );
    // Its tool stays in the list: the list of a conversation does not change.
    assert_eq!(names(&registry), ["write"]);
    registry.shutdown().await;
}

#[tokio::test]
async fn a_call_that_takes_too_long_times_out_and_is_cancelled_at_the_server() {
    let rig = Rig::new();
    let (name, mut spec) = rig.server(
        "sleepy",
        json!({"tools": [tool("hang"), tool("echo")], "calls": {"hang": [{"hang": true}]}}),
    );
    // Long enough for the call after it to be answered on a busy machine.
    spec.timeout = Some(Duration::from_millis(500));
    let registry = rig.start(vec![(name, spec)]).await;

    assert_eq!(
        call(&registry, "hang", json!({})).await,
        Err(McpFailure::TimedOut)
    );
    // A timeout is not a broken connection: the server keeps running, and
    // by the time it answers this call it has read the cancellation.
    assert_eq!(
        call(&registry, "echo", json!({})).await,
        Ok("{}".to_owned())
    );
    assert_eq!(rig.starts("sleepy"), 1);
    let received = rig.received("sleepy");
    assert_eq!(received[3]["method"], "tools/call");
    assert_eq!(
        received[4],
        json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {
            "requestId": received[3]["id"], "reason": "the call timed out",
        }})
    );
    registry.shutdown().await;
}

#[tokio::test]
async fn a_cancelled_call_returns_at_once_and_is_cancelled_at_the_server() {
    let rig = Rig::new();
    let registry = rig
        .start(vec![rig.server(
            "busy",
            json!({
                "gate": true,
                "tools": [tool("work"), tool("echo")],
                "calls": {"work": [{"open_gate": true}, {"hang": true}]},
            }),
        )])
        .await;

    let cancel = CancellationToken::new();
    let (outcome, ()) = tokio::join!(registry.call("work", json!({}), &cancel), async {
        // The server has the call in hand before it is cancelled.
        rig.gate_open("busy").await;
        cancel.cancel();
    });
    assert_eq!(outcome, Err(McpFailure::Cancelled));

    assert_eq!(
        call(&registry, "echo", json!({})).await,
        Ok("{}".to_owned())
    );
    let received = rig.received("busy");
    assert_eq!(
        received[4],
        json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {
            "requestId": received[3]["id"], "reason": "the user cancelled the call",
        }})
    );
    registry.shutdown().await;
}

#[tokio::test]
async fn a_call_cancelled_before_it_starts_sends_nothing() {
    let rig = Rig::new();
    let registry = rig
        .start(vec![rig.server("idle", json!({"tools": [tool("echo")]}))])
        .await;
    let cancel = CancellationToken::new();
    cancel.cancel();

    assert_eq!(
        registry.call("echo", json!({}), &cancel).await,
        Err(McpFailure::Cancelled)
    );
    registry.shutdown().await;
    rig.gone("idle").await;
    // Neither the call nor a cancellation of what was never sent.
    assert_eq!(
        rig.methods("idle"),
        ["initialize", "notifications/initialized", "tools/list"]
    );
}

#[tokio::test]
async fn a_call_whose_caller_walked_away_is_cancelled_at_the_server_and_forgotten() {
    let rig = Rig::new();
    let registry = rig
        .start(vec![rig.server(
            "busy",
            json!({
                "gate": true,
                "tools": [tool("work"), tool("echo")],
                "calls": {"work": [{"open_gate": true}, {"hang": true}]},
            }),
        )])
        .await;
    let connection = registry.servers[0].connection().unwrap();

    // The caller stops waiting once the server has the call in hand, as one
    // with a time limit of its own does: the future is dropped, no more.
    tokio::select! {
        outcome = call(&registry, "work", json!({})) => panic!("the call ended: {outcome:?}"),
        () = rig.gate_open("busy") => {}
    }
    assert_eq!(connection.in_flight(), 0);

    assert_eq!(
        call(&registry, "echo", json!({})).await,
        Ok("{}".to_owned())
    );
    let received = rig.received("busy");
    assert_eq!(
        received[4],
        json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {
            "requestId": received[3]["id"], "reason": "the call was abandoned",
        }})
    );
    registry.shutdown().await;
}

#[tokio::test]
async fn calls_that_cannot_be_sent_are_refused_without_reaching_a_server() {
    let rig = Rig::new();
    let registry = rig
        .start(vec![rig.server("plain", json!({"tools": [tool("echo")]}))])
        .await;

    assert_eq!(
        call(&registry, "missing", json!({})).await,
        Err(McpFailure::Tool("unknown MCP tool: missing".into()))
    );
    assert_eq!(
        call(&registry, "echo", json!(["not", "an", "object"])).await,
        Err(McpFailure::Tool(
            "the arguments of an MCP tool must be a JSON object".into()
        ))
    );
    registry.shutdown().await;
    assert_eq!(rig.calls("plain"), Vec::<Value>::new());
}

#[tokio::test]
async fn a_name_already_taken_is_offered_with_its_server_in_front() {
    let rig = Rig::new();
    let registry = rig
        .start(vec![
            rig.server(
                "files",
                json!({"tools": [tool("read_file"), tool("search")]}),
            ),
            rig.server(
                "web",
                json!({"tools": [tool("search"), tool("fetch.page")]}),
            ),
        ])
        .await;

    assert_eq!(
        names(&registry),
        ["files__read_file", "search", "web__search", "fetch_page"]
    );
    // The server is called by the name it gave.
    call(&registry, "files__read_file", json!({}))
        .await
        .unwrap();
    call(&registry, "search", json!({})).await.unwrap();
    call(&registry, "web__search", json!({})).await.unwrap();
    call(&registry, "fetch_page", json!({})).await.unwrap();
    let called = |server: &str| -> Vec<Value> {
        rig.calls(server)
            .into_iter()
            .map(|params| params["name"].clone())
            .collect()
    };
    assert_eq!(called("files"), ["read_file", "search"]);
    assert_eq!(called("web"), ["search", "fetch.page"]);
    registry.shutdown().await;
}

#[tokio::test]
async fn a_server_that_fails_to_start_is_reported_and_the_others_run() {
    let rig = Rig::new();
    let missing = McpServer {
        command: rig
            .dir
            .path()
            .join("no-such-server")
            .to_str()
            .unwrap()
            .to_owned(),
        args: Vec::new(),
        env: BTreeMap::new(),
        timeout: None,
    };
    let registry = rig
        .start(vec![
            ("absent".to_owned(), missing),
            rig.server("ancient", json!({"revision": "2023-01-01", "tools": [tool("a")]})),
            rig.server("crashing", json!({"exit_on_start": {"start": 1, "code": 7}})),
            rig.server("good", json!({"tools": [tool("works")]})),
            rig.server("mute", json!({"capabilities": {"prompts": {}}})),
            rig.server(
                "rude",
                json!({"tools": [tool("a")], "refuse_listing": {"code": -32603, "message": "boom"}}),
            ),
        ])
        .await;

    assert_eq!(names(&registry), ["works"]);
    assert_eq!(
        call(&registry, "works", json!({})).await,
        Ok("{}".to_owned())
    );
    let absent = down_reason(&registry, "absent");
    assert!(
        absent.ends_with("no-such-server: command not found"),
        "{absent}"
    );
    assert_eq!(
        down_reason(&registry, "ancient"),
        "the server speaks MCP revision `2023-01-01`, which this client does not"
    );
    assert_eq!(
        down_reason(&registry, "crashing"),
        "the server exited with status 7 before it was ready"
    );
    assert_eq!(down_reason(&registry, "mute"), "the server offers no tools");
    assert_eq!(
        down_reason(&registry, "rude"),
        "the server refused `tools/list`: boom (code -32603)"
    );
    assert_eq!(registry.servers()[3].state, ServerState::Running);
    // A server that was ruled out is not left running.
    for server in ["ancient", "crashing", "mute", "rude"] {
        rig.gone(server).await;
    }
    registry.shutdown().await;
}

#[tokio::test]
async fn a_tool_list_without_end_is_given_up_on() {
    let rig = Rig::new();
    let registry = rig
        .start(vec![
            rig.server("crowded", json!({"generated_tools": 1001})),
            rig.server(
                "endless",
                json!({"tools": [tool("one")], "endless_listing": true}),
            ),
            rig.server("full", json!({"generated_tools": 1000})),
        ])
        .await;

    assert_eq!(
        down_reason(&registry, "crowded"),
        "the server lists more than 1000 tools"
    );
    assert_eq!(
        down_reason(&registry, "endless"),
        "the server lists its tools on more than 100 pages"
    );
    for server in ["crowded", "endless"] {
        rig.gone(server).await;
    }
    let listings = rig
        .methods("endless")
        .iter()
        .filter(|method| *method == "tools/list")
        .count();
    assert_eq!(listings, 100);
    // The limit itself is still a list this client takes.
    assert_eq!(registry.tools().len(), 1000);
    registry.shutdown().await;
}

#[tokio::test]
async fn a_server_that_refuses_the_newest_revision_is_started_again_with_one_it_has() {
    let rig = Rig::new();
    let registry = rig
        .start(vec![
            rig.server(
                "locked",
                json!({
                    "tools": [tool("a")],
                    "refuse_initialize": {"code": -32000, "message": "no API key"},
                }),
            ),
            rig.server(
                "strict",
                json!({"only_revision": "2024-11-05", "tools": [tool("echo")]}),
            ),
        ])
        .await;

    assert_eq!(
        call(&registry, "echo", json!({"a": 1})).await,
        Ok(r#"{"a":1}"#.to_owned())
    );
    let asked = |server: &str| -> Vec<Value> {
        rig.received(server)
            .into_iter()
            .filter(|message| message["method"] == "initialize")
            .map(|message| message["params"]["protocolVersion"].clone())
            .collect()
    };
    assert_eq!(asked("strict"), ["2025-06-18", "2024-11-05"]);
    assert_eq!(rig.starts("strict"), 2);

    // A refusal that is not about the revision is not answered with another.
    assert_eq!(
        down_reason(&registry, "locked"),
        "the server refused `initialize`: no API key (code -32000)"
    );
    assert_eq!(asked("locked"), ["2025-06-18"]);
    registry.shutdown().await;
}

#[tokio::test]
async fn a_message_past_the_size_or_value_limit_ends_the_connection_for_that_reason() {
    let rig = Rig::new();
    let notices = Arc::new(Mutex::new(Vec::new()));
    let seen = notices.clone();
    let registry = rig
        .start(vec![rig.server(
            "flooding",
            json!({
                "tools": [tool("dump"), tool("count"), tool("echo")],
                "calls": {
                    "dump": [{"flood": 32 * 1024 * 1024 + 1}],
                    "count": [{"values": 1_000_000}],
                },
            }),
        )])
        .await
        .with_notices(move |text| seen.lock().unwrap().push(text.to_owned()));
    let stopped = |why: &str| {
        Err(McpFailure::Transport(format!(
            "MCP server `flooding` stopped during the call ({why}). It is running again, but the \
             call was not repeated: it may already have taken effect."
        )))
    };
    let too_long = "the server sent a message longer than 32 MiB";
    let too_many = "the server sent a message of more than 1 million values";

    assert_eq!(call(&registry, "dump", json!({})).await, stopped(too_long));
    assert_eq!(rig.starts("flooding"), 2);
    assert_eq!(call(&registry, "count", json!({})).await, stopped(too_many));
    assert_eq!(rig.starts("flooding"), 3);
    assert_eq!(
        call(&registry, "echo", json!({})).await,
        Ok("{}".to_owned())
    );

    // The reason is what the server did, not how it took being stopped for
    // it, and the log says the same.
    assert_eq!(
        *notices.lock().unwrap(),
        [
            format!("MCP server `flooding` stopped ({too_long}) and was restarted"),
            format!("MCP server `flooding` stopped ({too_many}) and was restarted"),
        ]
    );
    registry.shutdown().await;
    let log = rig.log("flooding");
    assert!(log.contains(&format!("[gpterminal] {too_long}\n")), "{log}");
    assert!(log.contains(&format!("[gpterminal] {too_many}\n")), "{log}");
}

#[tokio::test]
async fn a_server_whose_first_message_is_too_long_is_reported_for_that() {
    let rig = Rig::new();
    let registry = rig
        .start(vec![rig.server(
            "babbling",
            json!({"flood_at_start": 32 * 1024 * 1024 + 1, "tools": [tool("a")]}),
        )])
        .await;

    assert_eq!(
        down_reason(&registry, "babbling"),
        "the server sent a message longer than 32 MiB before it was ready"
    );
    rig.gone("babbling").await;
    let log = rig.log("babbling");
    assert!(
        log.contains("[gpterminal] the server sent a message longer than 32 MiB\n"),
        "{log}"
    );
}

// The bystander is started the way `Program::status` starts a child on
// Unix, inside the server's process group. What the same call does with a
// Windows job object could not be tried here.
#[cfg(unix)]
#[tokio::test]
async fn a_server_that_exits_is_noticed_while_a_process_it_started_holds_its_pipes() {
    let rig = Rig::new();
    let notices = Arc::new(Mutex::new(Vec::new()));
    let seen = notices.clone();
    let (name, mut spec) = rig.server(
        "launcher",
        json!({
            "tools": [read_only_tool("lookup")],
            "calls": {"lookup": [
                {"leave_behind": true, "on_start": 1},
                {"exit": 7, "on_start": 1},
                {"echo": true},
            ]},
        }),
    );
    // Nothing closes the pipes, so if the exit went unnoticed the call would
    // end only at its limit.
    spec.timeout = Some(PATIENCE);
    let registry = rig
        .start(vec![(name, spec)])
        .await
        .with_notices(move |text| seen.lock().unwrap().push(text.to_owned()));

    assert_eq!(
        call(&registry, "lookup", json!({"key": "k"})).await,
        Ok(r#"{"key":"k"}"#.to_owned())
    );
    assert_eq!(
        *notices.lock().unwrap(),
        ["MCP server `launcher` stopped (the server exited with status 7) and was restarted"]
    );
    assert_eq!(rig.starts("launcher"), 2);
    // What the server left running went with it.
    rig.unlocked("launcher", "bystander", "the bystander is still running")
        .await;
    registry.shutdown().await;
}

#[tokio::test]
async fn shutdown_does_not_wait_for_a_restart_that_is_under_way() {
    let rig = Rig::new();
    // The second start never answers, and may take longer over it than this
    // test waits for anything.
    let limits = Limits {
        startup: PATIENCE * 4,
        ..Limits::DEFAULT
    };
    let registry = rig
        .start_with(
            vec![rig.server(
                "stuck",
                json!({
                    "tools": [tool("write")],
                    "calls": {"write": [{"exit": 3}]},
                    "silent_on_start": 2,
                }),
            )],
            &[],
            limits,
            Redactor::new(),
        )
        .await;

    let shut_down = async {
        while rig.starts("stuck") < 2 {
            tokio::task::yield_now().await;
        }
        tokio::time::timeout(PATIENCE, registry.shutdown())
            .await
            .expect("shutdown does not wait for the restart");
    };
    let (outcome, ()) = tokio::join!(call(&registry, "write", json!({})), shut_down);

    assert_eq!(
        outcome,
        Err(McpFailure::Transport(
            "MCP server `stuck` is not running: the session ended".into()
        ))
    );
    rig.gone("stuck").await;
}

#[tokio::test]
async fn a_server_that_never_answers_is_given_up_on_and_stopped() {
    let rig = Rig::new();
    let limits = Limits {
        startup: Duration::from_millis(300),
        ..Limits::DEFAULT
    };
    // No second server here to show that the others start: under this
    // limit it would have to, however busy the machine is.
    let registry = rig
        .start_with(
            vec![rig.server("silent", json!({"silent": true, "tools": [tool("never")]}))],
            &[],
            limits,
            Redactor::new(),
        )
        .await;

    assert_eq!(
        down_reason(&registry, "silent"),
        "the server was not ready within 0.3s"
    );
    assert_eq!(registry.tools(), Vec::new());
    rig.gone("silent").await;
    // `initialize` is the one request the protocol forbids cancelling.
    assert_eq!(rig.methods("silent"), ["initialize"]);
    registry.shutdown().await;
}

#[tokio::test]
async fn starting_can_be_cancelled() {
    let rig = Rig::new();
    let cancel = CancellationToken::new();
    cancel.cancel();
    let servers = BTreeMap::from([rig.server("late", json!({"silent": true}))]);
    let registry = Registry::start_servers(
        &servers,
        &[],
        &rig.dir.path().join("logs"),
        &Redactor::new(),
        Limits::DEFAULT,
        &cancel,
    )
    .await;

    assert_eq!(down_reason(&registry, "late"), "starting was cancelled");
    rig.gone("late").await;
}

#[tokio::test]
async fn a_command_off_the_allowlist_is_never_started() {
    let rig = Rig::new();
    let (name, spec) = rig.server("blocked", json!({"tools": [tool("a")]}));
    let base = std::path::Path::new(&spec.command)
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let registry = rig
        .start_with(
            vec![(name, spec)],
            &["npx", "uvx"],
            Limits::DEFAULT,
            Redactor::new(),
        )
        .await;

    assert_eq!(
        down_reason(&registry, "blocked"),
        format!(
            "mcp: server command not allowed: \"{base}\" (allow it via GPTERMINAL_MCP_ALLOWLIST)"
        )
    );
    assert_eq!(registry.tools(), Vec::new());
    assert_eq!(rig.starts("blocked"), 0);

    // Listed by its file name, the same command starts.
    let allowed = rig
        .start_with(
            vec![rig.server("blocked", json!({"tools": [tool("a")]}))],
            &["npx", &base],
            Limits::DEFAULT,
            Redactor::new(),
        )
        .await;
    assert_eq!(names(&allowed), ["a"]);
    allowed.shutdown().await;
}

#[tokio::test]
async fn a_server_that_speaks_the_oldest_revision_still_works() {
    let rig = Rig::new();
    let registry = rig
        .start(vec![rig.server(
            "old",
            json!({"revision": "2024-11-05", "tools": [tool("echo")]}),
        )])
        .await;
    assert_eq!(
        call(&registry, "echo", json!({"a": 1})).await,
        Ok(r#"{"a":1}"#.to_owned())
    );
    registry.shutdown().await;
}

#[tokio::test]
async fn a_long_result_is_cut_to_the_limit_and_says_so() {
    let rig = Rig::new();
    let registry = rig
        .start(vec![rig.server(
            "verbose",
            json!({"tools": [tool("dump"), tool("nothing")], "calls": {
                "dump": [{"fill": 70_000}],
                "nothing": [{"answer": {"content": []}}],
            }}),
        )])
        .await;

    let text = call(&registry, "dump", json!({})).await.unwrap();
    assert_eq!(text.chars().count(), 60_000);
    assert!(text.ends_with("éé\n...[truncated]"));
    assert_eq!(
        call(&registry, "nothing", json!({})).await,
        Ok("(no output)".to_owned())
    );
    registry.shutdown().await;
}

#[tokio::test]
async fn a_server_gets_its_configured_environment_on_top_of_the_inherited_one() {
    let rig = Rig::new();
    let (name, mut spec) = rig.server(
        "env",
        json!({"tools": [tool("token"), tool("path")], "calls": {
            "token": [{"env": "Mcp_Test_Token"}],
            "path": [{"env": "PATH"}],
        }}),
    );
    // The name keeps its case on the way to the server.
    spec.env
        .insert("Mcp_Test_Token".into(), "from-config".into());
    let registry = rig.start(vec![(name, spec)]).await;

    assert_eq!(
        call(&registry, "token", json!({})).await,
        Ok("from-config".to_owned())
    );
    assert_eq!(
        call(&registry, "path", json!({})).await.ok(),
        std::env::var("PATH").ok()
    );
    registry.shutdown().await;
}

#[tokio::test]
async fn what_a_server_writes_to_stderr_goes_to_its_log_with_secrets_masked() {
    let rig = Rig::new();
    let redactor = Redactor::new().with_secrets(["tok-4f9a8b7c6d5e"]);
    let registry = rig
        .start_with(
            vec![rig.server(
                "noisy",
                json!({"stderr": ["warming up", "using token tok-4f9a8b7c6d5e"], "tools": [tool("a")]}),
            )],
            &[],
            Limits::DEFAULT,
            redactor,
        )
        .await;
    registry.shutdown().await;

    let log = rig.log("noisy");
    let lines: Vec<&str> = log.lines().collect();
    assert!(lines[0].starts_with("[gpterminal] starting "), "{log}");
    assert!(
        lines[0].ends_with(" --exact mcp::tests::scripted_server --nocapture"),
        "{log}"
    );
    assert!(lines.contains(&"warming up"), "{log}");
    assert!(lines.contains(&"using token «REDACTED»"), "{log}");
    assert!(!log.contains("tok-4f9a8b7c6d5e"), "{log}");
}

#[tokio::test]
async fn shutdown_ends_a_server_by_closing_its_input() {
    let rig = Rig::new();
    let registry = rig
        .start(vec![rig.server("tidy", json!({"tools": [tool("echo")]}))])
        .await;
    registry.shutdown().await;

    rig.gone("tidy").await;
    // The scripted server writes this when its input ends, before it exits.
    assert!(rig.state("tidy").join("saw-end-of-input").exists());
    assert_eq!(
        call(&registry, "echo", json!({})).await,
        Err(McpFailure::Transport(
            "MCP server `tidy` is not running: the session ended".into()
        ))
    );
    assert_eq!(rig.starts("tidy"), 1);
}

#[tokio::test]
async fn shutdown_stops_a_server_that_ignores_the_end_of_its_input() {
    let rig = Rig::new();
    let limits = Limits {
        exit: Duration::from_millis(100),
        stop: Duration::from_millis(100),
        ..Limits::DEFAULT
    };
    let registry = rig
        .start_with(
            vec![rig.server("stubborn", json!({"linger": true, "tools": [tool("a")]}))],
            &[],
            limits,
            Redactor::new(),
        )
        .await;
    registry.shutdown().await;
    rig.gone("stubborn").await;
}

#[tokio::test]
async fn dropping_the_registry_leaves_no_server_behind() {
    let rig = Rig::new();
    let registry = rig
        .start(vec![
            rig.server("one", json!({"linger": true, "tools": [tool("a")]})),
            rig.server("two", json!({"tools": [tool("b")]})),
        ])
        .await;
    drop(registry);
    rig.gone("one").await;
    rig.gone("two").await;
}

#[tokio::test]
async fn the_registry_starts_what_the_settings_name() {
    let dir = tempfile::tempdir().unwrap();
    let rig = Rig::new();
    let (_, kept) = rig.server("kept", json!({"tools": [read_only_tool("peek")]}));
    let config = json!({
        "mcp_allowlist": [std::path::Path::new(&kept.command).file_name().unwrap().to_str().unwrap()],
        "mcp_servers": {
            "kept": {"command": kept.command, "args": kept.args, "env": kept.env, "timeout": 30},
            "refused": {"command": "/bin/definitely-not-listed"},
        },
    });
    // JSON is YAML: the configuration is written as the user could have.
    std::fs::write(dir.path().join("config.yaml"), config.to_string()).unwrap();
    let paths = Paths::at(dir.path());
    let settings = Settings::load(&paths, &MapEnv::new(), &Overrides::default()).unwrap();

    let registry = Registry::start(
        &settings,
        &paths,
        &Redactor::new(),
        &CancellationToken::new(),
    )
    .await;

    assert_eq!(names(&registry), ["peek"]);
    assert_eq!(
        call(&registry, "peek", json!({})).await,
        Ok("{}".to_owned())
    );
    assert_eq!(
        down_reason(&registry, "refused"),
        "mcp: server command not allowed: \"definitely-not-listed\" (allow it via \
         GPTERMINAL_MCP_ALLOWLIST)"
    );
    registry.shutdown().await;
    assert!(dir.path().join("logs").join("mcp-kept.log").exists());
}
