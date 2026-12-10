//! `gpterminal serve` as a GUI client runs it: the built binary on pipes,
//! against a provider that answers from a script. Each test is a recorded
//! exchange: the requests a client sends and the events it must read back.

// The exchanges run commands through `sh`, and the server is fed and read
// over pipes while it runs.
#![cfg(unix)]

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpterminal_exec::{ChildStdin, ChildStdout, PipedChild, Program};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use crate::support::{Sandbox, finish};

const KEY: &str = "sk-test-0123456789abcdefghij";
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// How long the server gets for one event. Nothing waits this long unless
/// the event never comes.
const PATIENCE: Duration = Duration::from_secs(60);

/// Hands out the scripted replies in order.
#[derive(Clone, Default)]
struct Script(Arc<Mutex<VecDeque<ResponseTemplate>>>);

impl Respond for Script {
    fn respond(&self, _request: &Request) -> ResponseTemplate {
        let scripted = self.0.lock().expect("lock").pop_front();
        // A status the client does not try again.
        scripted.unwrap_or_else(|| {
            ResponseTemplate::new(400)
                .set_body_json(json!({"error": {"message": "the test scripted no further reply"}}))
        })
    }
}

/// An OpenAI-compatible server on a local port.
struct Model {
    server: MockServer,
    script: Script,
}

impl Model {
    async fn start() -> Model {
        let server = MockServer::start().await;
        let script = Script::default();
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(script.clone())
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "object": "list",
                "data": [{"id": "b-model", "object": "model"}, {"id": "a-model", "object": "model"}],
            })))
            .mount(&server)
            .await;
        Model { server, script }
    }

    fn base_url(&self) -> String {
        format!("{}/v1", self.server.uri())
    }

    fn reply(&self, reply: ResponseTemplate) {
        self.script.0.lock().expect("lock").push_back(reply);
    }

    /// The bodies of the chat requests received so far, oldest first.
    async fn requests(&self) -> Vec<Value> {
        self.server
            .received_requests()
            .await
            .expect("requests are recorded")
            .iter()
            .filter(|request| request.method.as_str() == "POST")
            .map(|request| request.body_json().expect("a JSON body"))
            .collect()
    }
}

/// One streamed chat completion: the deltas, the finish reason and the
/// usage chunk, in the wire format of the Chat Completions API.
fn completion(deltas: &[Value], finish_reason: &str) -> ResponseTemplate {
    let mut body = String::new();
    for delta in deltas {
        let chunk = json!({"choices": [{"index": 0, "delta": delta, "finish_reason": null}]});
        body.push_str(&format!("data: {chunk}\n\n"));
    }
    let last = json!({"choices": [{"index": 0, "delta": {}, "finish_reason": finish_reason}]});
    let usage = json!({
        "choices": [],
        "usage": {"prompt_tokens": 21, "completion_tokens": 4, "total_tokens": 25},
    });
    body.push_str(&format!(
        "data: {last}\n\ndata: {usage}\n\ndata: [DONE]\n\n"
    ));
    ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
}

fn says(text: &str) -> ResponseTemplate {
    completion(&[json!({"content": text})], "stop")
}

/// An answer that calls one tool, after saying `said` when that is not empty.
fn calls(said: &str, id: &str, name: &str, arguments: Value) -> ResponseTemplate {
    let call = json!({"tool_calls": [{
        "index": 0,
        "id": id,
        "type": "function",
        "function": {"name": name, "arguments": arguments.to_string()},
    }]});
    if said.is_empty() {
        completion(&[call], "tool_calls")
    } else {
        completion(&[json!({"content": said}), call], "tool_calls")
    }
}

/// The server, running, and the client's ends of its pipes.
struct Served {
    child: PipedChild,
    stdin: Option<ChildStdin>,
    events: Lines<BufReader<ChildStdout>>,
}

/// How a server ended.
struct Ended {
    code: Option<i32>,
    /// What it still sent after the last event the test read.
    rest: Vec<Value>,
    stderr: String,
}

/// The directory the server is started in, beside the state directory.
fn work_dir(sandbox: &Sandbox) -> PathBuf {
    let dir = sandbox.config_dir().with_file_name("work");
    std::fs::create_dir_all(&dir).expect("the working directory");
    dir
}

fn event(line: &str) -> Value {
    serde_json::from_str(line).unwrap_or_else(|error| {
        panic!("standard output carries protocol lines only: {line:?} ({error})")
    })
}

impl Served {
    /// Starts the server in the sandbox's working directory and reads its
    /// `ready`.
    async fn start(sandbox: &Sandbox, model: &Model) -> Served {
        let work = work_dir(sandbox);
        let (set, removed) = sandbox.environment();
        let mut program = Program::new(env!("CARGO_BIN_EXE_gpterminal"))
            .args(["--api-base-url", &model.base_url(), "--api-key", KEY])
            .args(["serve", "--stdio"])
            .current_dir(&work)
            .envs(set)
            // Commands run through a shell that reads no startup file, and
            // nothing looks into the real home directory.
            .env("SHELL", "/bin/sh")
            .env("HOME", &work);
        for name in removed {
            program = program.env_remove(name);
        }
        let mut child = program.spawn_piped().expect("start the server");
        let stdout = child.stdout.take().expect("stdout is piped");
        let mut served = Served {
            stdin: child.stdin.take(),
            events: BufReader::new(stdout).lines(),
            child,
        };
        assert_eq!(
            served.next().await,
            json!({"type": "ready", "schema_version": 1, "version": VERSION})
        );
        served
    }

    async fn send(&mut self, request: Value) {
        let stdin = self.stdin.as_mut().expect("the input is open");
        stdin
            .write_all(format!("{request}\n").as_bytes())
            .await
            .expect("the server reads its input");
        stdin.flush().await.expect("flush");
    }

    async fn next(&mut self) -> Value {
        let line = tokio::time::timeout(PATIENCE, self.events.next_line())
            .await
            .expect("the next event arrives")
            .expect("standard output can be read")
            .expect("the server is still running");
        event(&line)
    }

    /// Reads up to and including the first event of type `kind`.
    async fn until(&mut self, kind: &str) -> Vec<Value> {
        let mut events = Vec::new();
        loop {
            let event = self.next().await;
            let found = event["type"] == kind;
            events.push(event);
            if found {
                return events;
            }
        }
    }

    /// Sends a prompt and reads its events, `done` included.
    async fn turn(&mut self, prompt: Value) -> Vec<Value> {
        self.send(prompt).await;
        self.until("done").await
    }

    /// Sends a request that is answered with one event, and returns it.
    async fn ask(&mut self, request: Value) -> Value {
        self.send(request).await;
        self.next().await
    }

    /// Closes the input and waits for the server to exit.
    async fn end(mut self) -> Ended {
        drop(self.stdin.take());
        self.exited().await
    }

    /// Waits for the server to exit, with the input as it is.
    async fn exited(mut self) -> Ended {
        let mut rest = Vec::new();
        while let Some(line) = tokio::time::timeout(PATIENCE, self.events.next_line())
            .await
            .expect("the server closes its output")
            .expect("standard output can be read")
        {
            rest.push(event(&line));
        }
        let exit = tokio::time::timeout(PATIENCE, self.child.wait())
            .await
            .expect("the server exits")
            .expect("wait for the server");
        let mut stderr = String::new();
        if let Some(mut pipe) = self.child.stderr.take() {
            pipe.read_to_string(&mut stderr).await.expect("read stderr");
        }
        Ended {
            code: exit.code,
            rest,
            stderr,
        }
    }
}

fn kinds(events: &[Value]) -> Vec<&str> {
    events
        .iter()
        .map(|event| event["type"].as_str().expect("an event has a type"))
        .collect()
}

/// The events without the bookkeeping whose place in the order is not part
/// of an exchange: token counts.
fn spoken(events: &[Value]) -> Vec<Value> {
    events
        .iter()
        .filter(|event| event["type"] != "usage")
        .cloned()
        .collect()
}

fn the<'a>(events: &'a [Value], kind: &str) -> &'a Value {
    let mut found = events.iter().filter(|event| event["type"] == kind);
    let event = found
        .next()
        .unwrap_or_else(|| panic!("no {kind} in {events:#?}"));
    assert!(
        found.next().is_none(),
        "more than one {kind} in {events:#?}"
    );
    event
}

fn roles(request: &Value) -> Vec<&str> {
    request["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .map(|message| message["role"].as_str().expect("a role"))
        .collect()
}

fn same_dir(reported: &Value, expected: &Path) -> bool {
    let reported = Path::new(reported.as_str().expect("a path"));
    reported.canonicalize().expect("the reported directory")
        == expected.canonicalize().expect("the expected directory")
}

#[tokio::test(flavor = "multi_thread")]
async fn an_approved_command_runs_and_the_turn_reads_as_the_3x_trace() {
    let model = Model::start().await;
    model.reply(calls(
        "I will run it.",
        "call_1",
        "run_command",
        json!({"command": "touch created.txt"}),
    ));
    model.reply(completion(
        &[
            json!({"reasoning_content": "final reasoning"}),
            json!({"content": "Done."}),
        ],
        "stop",
    ));
    let sandbox = Sandbox::new();
    let work = work_dir(&sandbox);
    let mut served = Served::start(&sandbox, &model).await;

    served
        .send(json!({
            "type": "prompt", "request_id": "r1", "text": "cmd please", "session": "wire demo",
        }))
        .await;
    let asked = spoken(&served.until("approval_request").await);
    assert_eq!(
        asked[..3],
        [
            json!({"type": "session_started", "request_id": "r1", "session_id": "wire demo", "version": VERSION}),
            json!({"type": "content", "request_id": "r1", "delta": "I will run it."}),
            json!({
                "type": "tool_call", "request_id": "r1", "call_id": "call_1",
                "name": "run_command", "args": "{\"command\":\"touch created.txt\"}",
            }),
        ]
    );
    let question = &asked[3];
    assert!(same_dir(&question["cwd"], &work), "{question}");
    let mut expected = json!({
        "type": "approval_request",
        "request_id": "r1",
        "call_id": "call_1",
        "name": "run_command",
        "approval_id": "approval_1",
        "kind": "command",
        "command": "touch created.txt",
        "action": "command",
        "policy": {"decision": "allowed", "reasons": []},
        "auto_approve_scope": "commands the policy allows, for this session",
    });
    expected["cwd"] = question["cwd"].clone();
    // No model was asked for an opinion that nobody requested.
    assert_eq!(*question, expected);
    assert_eq!(asked.len(), 4);
    assert!(!work.join("created.txt").exists());

    served
        .send(json!({"type": "approval_response", "approval_id": "approval_1", "approved": true}))
        .await;
    let rest = served.until("done").await;
    assert_eq!(
        spoken(&rest),
        [
            json!({
                "type": "tool_result", "request_id": "r1", "call_id": "call_1", "name": "run_command",
                "result": "Command: touch created.txt\nExit code: 0\nOutput:\n(no output)",
                "status": "ok",
            }),
            // Reasoning comes before the text it led to, as it arrives.
            json!({"type": "thinking", "request_id": "r1", "delta": "final reasoning"}),
            json!({"type": "content", "request_id": "r1", "delta": "Done."}),
            json!({"type": "done", "request_id": "r1", "stop_reason": "complete"}),
        ]
    );
    assert!(work.join("created.txt").exists());
    let usage = the(&rest, "usage");
    assert_eq!(usage["request_id"], "r1");
    assert_eq!(usage["input_tokens"], 21);
    assert_eq!(usage["output_tokens"], 4);
    assert!(
        usage["context_window"]
            .as_u64()
            .is_some_and(|window| window > 0)
    );

    let requests = model.requests().await;
    assert_eq!(requests.len(), 2);
    assert_eq!(roles(&requests[1]), ["system", "user", "assistant", "tool"]);

    // The session was saved with what was shown, and reads back that way.
    let listed = served
        .ask(json!({"type": "sessions_list", "request_id": "s1"}))
        .await;
    let sessions = listed["data"].as_array().expect("an array");
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["name"], "wire_demo");
    assert_eq!(sessions[0]["kind"], "code");
    assert_eq!(sessions[0]["messages"], 2);
    assert_eq!(sessions[0]["preview"], "Done.");
    assert_eq!(
        served
            .ask(json!({"type": "session_resume", "request_id": "s2", "session": "wire demo"}))
            .await,
        json!({
            "type": "result", "request_id": "s2",
            "data": {"kind": "code", "messages": 2, "session": "wire demo"},
        })
    );

    // Resumed from its file, the session goes on where it stopped.
    model.reply(says("Nothing else."));
    let again = served
        .turn(json!({"type": "prompt", "request_id": "r2", "text": "anything else?", "session": "wire demo"}))
        .await;
    assert_eq!(the(&again, "done")["stop_reason"], "complete");
    let requests = model.requests().await;
    assert_eq!(
        roles(&requests[2]),
        ["system", "user", "assistant", "tool", "assistant", "user"]
    );

    let ended = served.end().await;
    assert_eq!(ended.code, Some(0));
    assert_eq!(ended.rest, [] as [Value; 0]);
    assert_eq!(ended.stderr, "");

    let saved: Value = serde_json::from_slice(
        &std::fs::read(sandbox.config_dir().join("sessions").join("wire_demo.json"))
            .expect("the session file"),
    )
    .expect("the session is JSON");
    assert_eq!(saved["kind"], "code");
    assert_eq!(saved["name"], "wire_demo");
    let transcript = saved["chat"]["transcript"]
        .as_array()
        .expect("a transcript");
    let shown: Vec<(&str, &str)> = transcript
        .iter()
        .map(|entry| {
            (
                entry["role"].as_str().expect("a role"),
                entry["content"].as_str().expect("content"),
            )
        })
        .collect();
    assert_eq!(
        shown,
        [
            ("user", "cmd please"),
            ("assistant", "Done."),
            ("user", "anything else?"),
            ("assistant", "Nothing else."),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn auto_approve_stops_the_questions_it_names_for_that_conversation_only() {
    let model = Model::start().await;
    let write = |id: &str, file: &str, content: &str| {
        calls(
            "",
            id,
            "write_file",
            json!({"path": file, "content": content}),
        )
    };
    model.reply(write("call_1", "a.txt", "hello\n"));
    model.reply(write("call_2", "b.txt", "again\n"));
    model.reply(says("Both written."));
    let sandbox = Sandbox::new();
    let work = work_dir(&sandbox);
    let mut served = Served::start(&sandbox, &model).await;

    served
        .send(json!({
            "type": "prompt", "request_id": "r1", "text": "write two files", "session": "work",
        }))
        .await;
    let asked = served.until("approval_request").await;
    let question = the(&asked, "approval_request");
    assert_eq!(question["approval_id"], "approval_1");
    assert_eq!(question["kind"], "file_write");
    assert_eq!(question["action"], "file_write");
    assert_eq!(question["call_id"], "call_1");
    assert_eq!(question["name"], "write_file");
    assert_eq!(question["path"], "a.txt");
    assert_eq!(
        question["auto_approve_scope"],
        "file writes, for this session"
    );
    let diff = question["diff"].as_str().expect("a diff");
    // 3.x wrote `aa/` and `bb/` here.
    assert!(diff.contains("+++ b/a.txt"), "{diff}");
    assert!(diff.contains("\n+hello\n"), "{diff}");

    // An answer that carries an id is confirmed under that id.
    assert_eq!(
        served
            .ask(json!({
                "type": "approval_response", "request_id": "a1",
                "approval_id": "approval_1", "approved": true, "auto_approve": true,
            }))
            .await,
        json!({
            "type": "result", "request_id": "a1",
            "data": {"approval_id": "approval_1", "approved": true},
        })
    );
    let rest = served.until("done").await;
    assert_eq!(
        kinds(&spoken(&rest)),
        ["tool_result", "tool_call", "tool_result", "content", "done"]
    );
    assert_eq!(
        std::fs::read_to_string(work.join("a.txt")).expect("a.txt"),
        "hello\n"
    );
    assert_eq!(
        std::fs::read_to_string(work.join("b.txt")).expect("b.txt"),
        "again\n"
    );

    // The standing approval holds for the conversation's later prompts.
    model.reply(write("call_3", "c.txt", "third\n"));
    model.reply(says("Written."));
    let later = served
        .turn(
            json!({"type": "prompt", "request_id": "r2", "text": "and a third", "session": "work"}),
        )
        .await;
    assert!(!kinds(&later).contains(&"approval_request"), "{later:#?}");
    assert!(work.join("c.txt").exists());

    // A prompt without a session is another conversation: it asks again.
    model.reply(write("call_4", "e.txt", "fifth\n"));
    model.reply(says("Written too."));
    served
        .send(json!({"type": "prompt", "request_id": "r3", "text": "and a fifth"}))
        .await;
    let asked = served.until("approval_request").await;
    assert_eq!(the(&asked, "approval_request")["approval_id"], "approval_2");
    served
        .send(json!({"type": "approval_response", "approval_id": "approval_2", "approved": true}))
        .await;
    served.until("done").await;
    assert!(work.join("e.txt").exists());

    // Another session asks again, and a no is a no.
    model.reply(write("call_5", "d.txt", "fourth\n"));
    model.reply(says("Understood."));
    served
        .send(json!({"type": "prompt", "request_id": "r4", "text": "one more", "session": "other"}))
        .await;
    let asked = served.until("approval_request").await;
    assert_eq!(the(&asked, "approval_request")["approval_id"], "approval_3");
    served
        .send(json!({"type": "approval_response", "approval_id": "approval_3", "approved": false}))
        .await;
    let rest = served.until("done").await;
    assert_eq!(
        *the(&rest, "tool_result"),
        json!({
            "type": "tool_result", "request_id": "r4", "call_id": "call_5", "name": "write_file",
            "result": "Write rejected by user.", "is_error": true, "status": "denied",
        })
    );
    assert!(!work.join("d.txt").exists());
    assert_eq!(served.end().await.code, Some(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn while_a_prompt_runs_the_server_answers_refuses_a_second_and_takes_a_cancel() {
    let model = Model::start().await;
    model.reply(calls(
        "",
        "call_1",
        "run_command",
        json!({"command": "rm created.txt"}),
    ));
    let sandbox = Sandbox::new();
    let work = work_dir(&sandbox);
    std::fs::write(work.join("created.txt"), "").expect("write");
    let mut served = Served::start(&sandbox, &model).await;

    served
        .send(json!({"type": "prompt", "request_id": "r2", "text": "remove it"}))
        .await;
    served.until("approval_request").await;

    // 3.x sent the error and no `done`.
    assert_eq!(
        served
            .turn(json!({"type": "prompt", "request_id": "r3", "text": "and another"}))
            .await,
        [
            json!({
                "type": "error", "request_id": "r3",
                "message": "a prompt is already in flight; cancel it first",
            }),
            json!({"type": "done", "request_id": "r3", "stop_reason": "error"}),
        ]
    );
    assert_eq!(
        served
            .ask(json!({"type": "session_resume", "request_id": "s1", "session": "x"}))
            .await["message"],
        "cannot resume a session while a prompt is in flight; cancel it first"
    );
    assert_eq!(
        served
            .ask(json!({"type": "session_close", "request_id": "s2", "session": "x"}))
            .await["message"],
        "cannot close a session while a prompt is in flight; cancel it first"
    );
    assert_eq!(
        served
            .ask(json!({"type": "ping", "request_id": "p1"}))
            .await,
        json!({"type": "pong", "request_id": "p1"})
    );
    assert_eq!(
        served
            .ask(json!({"type": "models_list", "request_id": "m1"}))
            .await,
        json!({"type": "result", "request_id": "m1", "data": ["a-model", "b-model"]})
    );

    assert_eq!(
        served
            .ask(json!({"type": "cancel", "request_id": "c1"}))
            .await,
        json!({"type": "result", "request_id": "c1", "data": {"canceled": true}})
    );
    let rest = served.until("done").await;
    assert_eq!(kinds(&rest), ["tool_result", "done"]);
    assert_eq!(rest[0]["call_id"], "call_1");
    // What 3.x sent for a question the cancel took down.
    assert_eq!(rest[0]["result"], "Command rejected by user.");
    assert_eq!(rest[0]["is_error"], true);
    assert_eq!(rest[0]["status"], "canceled");
    assert_eq!(
        rest[1],
        json!({"type": "done", "request_id": "r2", "stop_reason": "canceled"})
    );
    assert!(work.join("created.txt").exists(), "nothing was removed");

    // The question went with the turn.
    assert_eq!(
        served
            .ask(
                json!({"type": "approval_response", "approval_id": "approval_1", "approved": true})
            )
            .await,
        json!({"type": "error", "message": "no pending approval approval_1"})
    );

    model.reply(says("Still here."));
    let next = served
        .turn(json!({"type": "prompt", "request_id": "r4", "text": "are you there?"}))
        .await;
    assert_eq!(the(&next, "content")["delta"], "Still here.");
    assert_eq!(the(&next, "done")["stop_reason"], "complete");
    assert_eq!(served.end().await.code, Some(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_end_of_the_input_lets_the_prompt_finish_with_its_questions_answered_no() {
    let model = Model::start().await;
    model.reply(calls(
        "",
        "call_1",
        "run_command",
        json!({"command": "touch created.txt"}),
    ));
    model.reply(says("Then I will not."));
    let sandbox = Sandbox::new();
    let base_url = model.base_url();

    // `printf '{"type":"prompt",...}\n' | gpterminal serve` printed only
    // `ready` in 3.x.
    let mut command = sandbox.run(&["--api-base-url", &base_url, "--api-key", KEY, "serve"]);
    command
        .env("SHELL", "/bin/sh")
        .write_stdin("{\"type\":\"prompt\",\"text\":\"make the file\"}");
    let piped = tokio::task::spawn_blocking(move || finish(&mut command))
        .await
        .expect("the run does not panic");

    assert_eq!(piped.code, Some(0), "{}", piped.stderr);
    assert_eq!(piped.stderr, "");
    let events: Vec<Value> = piped.stdout.lines().map(event).collect();
    // Which came first, the end of the input or the model's answer, decides
    // whether the question was still sent or a log line says it could not
    // be asked; the rest is the same either way.
    let told: Vec<&str> = kinds(&events)
        .into_iter()
        .filter(|kind| !["approval_request", "log", "usage"].contains(kind))
        .collect();
    let asked = events
        .iter()
        .filter(|event| event["type"] == "approval_request" || event["type"] == "log")
        .count();
    assert_eq!(asked, 1, "{events:#?}");
    assert_eq!(
        told,
        [
            "ready",
            "session_started",
            "tool_call",
            "tool_result",
            "content",
            "done",
        ]
    );
    // A prompt without an id has events without one.
    assert_eq!(
        events[1],
        json!({"type": "session_started", "version": VERSION})
    );
    let result = the(&events, "tool_result");
    assert_eq!(result["result"], "Command rejected by user.");
    assert_eq!(result["status"], "denied");
    assert_eq!(the(&events, "content")["delta"], "Then I will not.");
    assert_eq!(
        events[events.len() - 1],
        json!({"type": "done", "stop_reason": "complete"})
    );
    assert_eq!(model.requests().await.len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn each_prompt_without_a_session_is_a_conversation_of_its_own_as_in_3x() {
    let model = Model::start().await;
    model.reply(says("Hello Ada."));
    model.reply(says("I do not know."));
    model.reply(says("Hello Ada."));
    model.reply(says("Ada."));
    let sandbox = Sandbox::new();
    let mut served = Served::start(&sandbox, &model).await;

    let first = served
        .turn(json!({
            "type": "prompt", "request_id": "r1", "text": "My name is Ada.",
            "model": "special-model", "effort": "HIGH",
        }))
        .await;
    assert_eq!(the(&first, "done")["stop_reason"], "complete");
    let second = served
        .turn(json!({"type": "prompt", "request_id": "r2", "text": "What is my name?"}))
        .await;
    assert_eq!(the(&second, "content")["delta"], "I do not know.");
    assert_eq!(the(&second, "session_started").get("session_id"), None);

    let requests = model.requests().await;
    assert_eq!(requests[0]["model"], "special-model");
    assert_eq!(requests[0]["reasoning_effort"], "high");
    assert_eq!(roles(&requests[1]), ["system", "user"]);
    assert_eq!(requests[1]["messages"][1]["content"], "What is my name?");
    // The model and effort of the first prompt were its own.
    assert_eq!(requests[1]["model"], "gpt-6.2-sol");
    assert_eq!(requests[1].get("reasoning_effort"), None);
    assert_eq!(
        served
            .ask(json!({"type": "config_get", "request_id": "g1", "key": "model"}))
            .await["data"]["value"],
        "gpt-6.2-sol"
    );

    // A session goes on from prompt to prompt until it is closed.
    for (id, text) in [("r3", "My name is Ada."), ("r4", "What is my name?")] {
        served
            .turn(json!({"type": "prompt", "request_id": id, "text": text, "session": "ada"}))
            .await;
    }
    assert_eq!(
        roles(&model.requests().await[3]),
        ["system", "user", "assistant", "user"]
    );
    assert_eq!(
        served
            .ask(json!({"type": "session_close", "request_id": "c1", "session": "ada"}))
            .await,
        json!({"type": "result", "request_id": "c1", "data": {"closed": true, "session": "ada"}})
    );
    assert_eq!(
        served
            .ask(json!({"type": "session_close", "request_id": "c2"}))
            .await,
        json!({"type": "error", "request_id": "c2", "message": "session name required"})
    );
    assert_eq!(served.end().await.code, Some(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conversation_works_in_the_directory_of_its_prompt_and_knows_the_project() {
    let model = Model::start().await;
    model.reply(calls(
        "",
        "call_1",
        "run_command",
        json!({"command": "pwd"}),
    ));
    model.reply(says("Voila."));
    model.reply(says("Encore."));
    let sandbox = Sandbox::new();
    let project = work_dir(&sandbox).join("proj");
    std::fs::create_dir_all(&project).expect("the project");
    std::fs::write(project.join("AGENTS.md"), "Always answer in French.\n").expect("write");
    let mut served = Served::start(&sandbox, &model).await;

    let first = served
        .turn(
            json!({"type": "prompt", "request_id": "r1", "text": "where are we?", "cwd": project}),
        )
        .await;
    // An inspection command runs unasked, in the directory of the prompt.
    assert!(!kinds(&first).contains(&"approval_request"), "{first:#?}");
    let shown = project.canonicalize().expect("the project directory");
    let shown = shown.to_string_lossy();
    let result = the(&first, "tool_result")["result"]
        .as_str()
        .expect("a result");
    assert!(result.contains(shown.as_ref()), "{result}");
    // What the command printed arrived while it ran, under the call's id.
    let output: Vec<&Value> = first
        .iter()
        .filter(|event| event["type"] == "log" && event.get("level").is_none())
        .collect();
    assert_eq!(output.len(), 1, "{first:#?}");
    assert_eq!(output[0]["call_id"], "call_1");
    assert!(
        output[0]["text"]
            .as_str()
            .expect("text")
            .contains(shown.as_ref())
    );

    let requests = model.requests().await;
    let system = requests[0]["messages"][0]["content"]
        .as_str()
        .expect("a system prompt");
    assert!(system.contains("Always answer in French."), "{system}");

    // A new conversation without `cwd` starts where the last prompt worked.
    served
        .turn(json!({"type": "prompt", "request_id": "r2", "text": "encore", "session": "second"}))
        .await;
    let requests = model.requests().await;
    let system = requests[2]["messages"][0]["content"]
        .as_str()
        .expect("a system prompt");
    assert!(system.contains("Always answer in French."), "{system}");

    // 3.x reported the failure and ran the turn in the previous directory.
    let nowhere = served
        .turn(json!({"type": "prompt", "request_id": "r3", "text": "there", "cwd": "/no/such/dir"}))
        .await;
    assert_eq!(kinds(&nowhere), ["error", "done"]);
    let message = nowhere[0]["message"].as_str().expect("a message");
    assert!(message.starts_with("cwd: /no/such/dir: "), "{message}");
    assert_eq!(nowhere[1]["stop_reason"], "error");
    assert_eq!(model.requests().await.len(), 3);
    assert_eq!(served.end().await.code, Some(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chat_session_of_3x_stays_a_chat_and_keeps_its_transcript() {
    let model = Model::start().await;
    model.reply(says("Hello again."));
    let sandbox = Sandbox::new();
    let sessions = sandbox.config_dir().join("sessions");
    std::fs::create_dir_all(&sessions).expect("the sessions directory");
    let file = sessions.join("talk.json");
    std::fs::write(
        &file,
        json!({
            "kind": "chat",
            "name": "talk",
            "updated_at": "2026-12-01T10:00:00.123456Z",
            "chat": {
                "transcript": [
                    {"role": "user", "content": "hi", "timestamp": "10:00"},
                    {"role": "assistant", "content": "Hello.", "timestamp": "10:00"},
                ],
                "history": [
                    {"role": "system", "content": "the prompt of another day"},
                    {"role": "user", "content": "hi"},
                    {"role": "assistant", "content": "Hello."},
                ],
            },
        })
        .to_string(),
    )
    .expect("write the session");
    let mut served = Served::start(&sandbox, &model).await;

    let turn = served
        .turn(json!({"type": "prompt", "request_id": "r1", "text": "hi again", "session": "talk"}))
        .await;
    assert_eq!(the(&turn, "done")["stop_reason"], "complete");
    assert_eq!(served.end().await.code, Some(0));

    let request = &model.requests().await[0];
    assert_eq!(roles(request), ["system", "user", "assistant", "user"]);
    assert_ne!(
        request["messages"][0]["content"],
        "the prompt of another day"
    );
    // A chat has the tools of a chat: none that change anything.
    let offered: Vec<&str> = request["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .map(|tool| tool["function"]["name"].as_str().expect("a name"))
        .collect();
    assert!(offered.contains(&"read_file"), "{offered:?}");
    assert!(!offered.contains(&"write_file"), "{offered:?}");
    assert!(!offered.contains(&"execute_code"), "{offered:?}");

    // 3.x saved it as a code session with `"transcript": null`.
    let saved: Value =
        serde_json::from_slice(&std::fs::read(&file).expect("the session file")).expect("JSON");
    assert_eq!(saved["kind"], "chat");
    let transcript = saved["chat"]["transcript"]
        .as_array()
        .expect("a transcript");
    assert_eq!(transcript.len(), 4);
    assert_eq!(transcript[0]["timestamp"], "10:00");
    assert_eq!(transcript[3]["content"], "Hello again.");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_file_without_a_time_is_listed_at_the_zero_time_as_3x_listed_it() {
    let model = Model::start().await;
    let sandbox = Sandbox::new();
    let sessions = sandbox.config_dir().join("sessions");
    std::fs::create_dir_all(&sessions).expect("the sessions directory");
    std::fs::write(
        sessions.join("old.json"),
        json!({
            "kind": "chat",
            "name": "old",
            "chat": {"history": [{"role": "user", "content": "hi"}]},
        })
        .to_string(),
    )
    .expect("write the session");
    let mut served = Served::start(&sandbox, &model).await;

    let listed = served
        .ask(json!({"type": "sessions_list", "request_id": "s1"}))
        .await;
    assert_eq!(listed["data"][0]["name"], "old");
    assert_eq!(listed["data"][0]["updated_at"], "0001-01-01T00:00:00Z");
    assert_eq!(served.end().await.code, Some(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_that_runs_out_of_model_calls_says_so() {
    let model = Model::start().await;
    model.reply(calls(
        "",
        "call_1",
        "run_command",
        json!({"command": "pwd"}),
    ));
    let sandbox = Sandbox::new();
    sandbox.write_config("max_tool_rounds: 1\n");
    let mut served = Served::start(&sandbox, &model).await;

    let turn = served
        .turn(json!({"type": "prompt", "request_id": "r1", "text": "look around"}))
        .await;
    // 3.x ended such a turn as `complete`, without a word.
    let notice: Vec<&Value> = turn
        .iter()
        .filter(|event| event["type"] == "log" && event["level"] == "warn")
        .collect();
    assert_eq!(notice.len(), 1, "{turn:#?}");
    assert_eq!(
        notice[0]["text"],
        "stopped after 1 model call, the limit for one turn; ask to continue"
    );
    assert_eq!(
        turn[turn.len() - 1],
        json!({
            "type": "done",
            "request_id": "r1",
            "stop_reason": "complete",
            "stop_detail": "round_cap",
        })
    );
    assert_eq!(served.end().await.code, Some(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_the_output_limit_cut_short_ends_complete_and_says_why() {
    let model = Model::start().await;
    model.reply(completion(
        &[json!({"content": "The first half of the answer"})],
        "length",
    ));
    let sandbox = Sandbox::new();
    let mut served = Served::start(&sandbox, &model).await;

    let turn = served
        .turn(json!({"type": "prompt", "request_id": "r1", "text": "tell me everything"}))
        .await;
    assert_eq!(
        the(&turn, "log"),
        &json!({
            "type": "log", "request_id": "r1", "level": "warn",
            "text": "output cut at the token limit",
        })
    );
    // 3.x ended it as `complete`; `stop_detail` is what a newer client
    // reads the reason from.
    assert_eq!(
        turn[turn.len() - 1],
        json!({
            "type": "done", "request_id": "r1", "stop_reason": "complete",
            "stop_detail": "max_tokens",
        })
    );
    assert_eq!(served.end().await.code, Some(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_request_is_an_error_and_a_done_and_the_next_prompt_starts_clean() {
    let model = Model::start().await;
    model
        .reply(ResponseTemplate::new(400).set_body_json(
            json!({"error": {"message": "the model `gpt-6.2-sol` does not exist"}}),
        ));
    model.reply(says("Now it works."));
    let sandbox = Sandbox::new();
    let mut served = Served::start(&sandbox, &model).await;

    let failed = served
        .turn(json!({"type": "prompt", "request_id": "r1", "text": "first", "session": "fresh"}))
        .await;
    assert_eq!(kinds(&failed), ["session_started", "error", "done"]);
    assert_eq!(failed[1]["request_id"], "r1");
    let message = failed[1]["message"].as_str().expect("a message");
    assert!(message.contains("does not exist"), "{message}");
    assert_eq!(failed[2]["stop_reason"], "error");
    // Nothing was said, so no session was made of it.
    assert_eq!(
        served
            .ask(json!({"type": "sessions_list", "request_id": "s1"}))
            .await["data"],
        json!([])
    );

    let worked = served
        .turn(json!({"type": "prompt", "request_id": "r2", "text": "second", "session": "fresh"}))
        .await;
    assert_eq!(the(&worked, "done")["stop_reason"], "complete");
    let requests = model.requests().await;
    assert_eq!(roles(&requests[1]), ["system", "user"]);
    assert_eq!(requests[1]["messages"][1]["content"], "second");
    assert_eq!(served.end().await.code, Some(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_ends_the_running_prompt_first_and_sends_its_done_last() {
    let model = Model::start().await;
    model.reply(calls(
        "On it.",
        "call_1",
        "run_command",
        json!({"command": "touch created.txt"}),
    ));
    let sandbox = Sandbox::new();
    let mut served = Served::start(&sandbox, &model).await;

    served
        .send(json!({"type": "prompt", "request_id": "r1", "text": "make it", "session": "kept"}))
        .await;
    served.until("approval_request").await;
    served
        .send(json!({"type": "shutdown", "request_id": "q"}))
        .await;

    let ended = served.end().await;
    assert_eq!(ended.code, Some(0));
    assert_eq!(ended.stderr, "");
    assert_eq!(kinds(&ended.rest), ["tool_result", "done", "done"]);
    assert_eq!(
        ended.rest[1],
        json!({"type": "done", "request_id": "r1", "stop_reason": "canceled"})
    );
    assert_eq!(
        ended.rest[2],
        json!({"type": "done", "request_id": "q", "stop_reason": "shutdown"})
    );
    // What the turn had reached is in the session file.
    let saved: Value = serde_json::from_slice(
        &std::fs::read(sandbox.config_dir().join("sessions").join("kept.json"))
            .expect("the session was saved"),
    )
    .expect("JSON");
    assert_eq!(saved["chat"]["transcript"][0]["content"], "make it");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_signal_ends_the_running_prompt_saves_its_session_and_exits_with_its_status() {
    let model = Model::start().await;
    model.reply(calls(
        "On it.",
        "call_1",
        "run_command",
        json!({"command": "touch created.txt"}),
    ));
    let sandbox = Sandbox::new();
    let mut served = Served::start(&sandbox, &model).await;

    served
        .send(json!({"type": "prompt", "request_id": "r1", "text": "make it", "session": "kept"}))
        .await;
    served.until("approval_request").await;
    let pid = served
        .child
        .id()
        .expect("the server is running")
        .to_string();
    let sent = Program::new("kill")
        .args(["-TERM", &pid])
        .output()
        .await
        .expect("send the signal");
    assert!(sent.success(), "kill failed: {}", sent.stderr_text());

    // The input stays open: it is the signal that ends the server.
    let ended = served.exited().await;
    assert_eq!(ended.code, Some(143));
    assert_eq!(ended.stderr, "");
    assert_eq!(kinds(&ended.rest), ["tool_result", "done"]);
    assert_eq!(
        ended.rest[1],
        json!({"type": "done", "request_id": "r1", "stop_reason": "canceled"})
    );
    assert!(
        sandbox
            .config_dir()
            .join("sessions")
            .join("kept.json")
            .is_file()
    );
    assert!(!work_dir(&sandbox).join("created.txt").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_approval_mode_given_with_a_prompt_holds_for_that_prompt_only() {
    let model = Model::start().await;
    let touch = |id: &str, file: &str| {
        calls(
            "",
            id,
            "run_command",
            json!({"command": format!("touch {file}")}),
        )
    };
    model.reply(touch("call_1", "one.txt"));
    model.reply(says("Made."));
    model.reply(touch("call_2", "two.txt"));
    model.reply(says("Not made."));
    let sandbox = Sandbox::new();
    let work = work_dir(&sandbox);
    let mut served = Served::start(&sandbox, &model).await;

    let unasked = served
        .turn(json!({
            "type": "prompt", "request_id": "r1", "text": "make one", "session": "modes",
            "approval_mode": " YOLO ",
        }))
        .await;
    assert!(
        !kinds(&unasked).contains(&"approval_request"),
        "{unasked:#?}"
    );
    assert!(work.join("one.txt").exists());

    // The same conversation, back under the configured mode.
    served
        .send(json!({"type": "prompt", "request_id": "r2", "text": "make two", "session": "modes"}))
        .await;
    let asked = served.until("approval_request").await;
    assert_eq!(the(&asked, "approval_request")["command"], "touch two.txt");
    served
        .send(json!({"type": "approval_response", "approval_id": "approval_1", "approved": false}))
        .await;
    let rest = served.until("done").await;
    assert_eq!(
        the(&rest, "tool_result")["result"],
        "Command rejected by user."
    );
    assert!(!work.join("two.txt").exists());
    let requests = model.requests().await;
    assert_eq!(
        roles(&requests[2]),
        ["system", "user", "assistant", "tool", "assistant", "user"]
    );
    assert_eq!(served.end().await.code, Some(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_prompt_for_a_provider_that_cannot_be_used_leaves_the_conversation_as_it_was() {
    let model = Model::start().await;
    model.reply(says("Hello Ada."));
    model.reply(says("Ada."));
    let sandbox = Sandbox::new();
    let mut served = Served::start(&sandbox, &model).await;

    served
        .turn(json!({"type": "prompt", "request_id": "r1", "text": "My name is Ada.", "session": "ada"}))
        .await;
    let refused = served
        .turn(json!({
            "type": "prompt", "request_id": "r2", "text": "What is my name?", "session": "ada",
            "provider": "Gemini",
        }))
        .await;
    // No key for that provider: the prompt ends before anything is sent.
    assert_eq!(kinds(&refused), ["error", "done"]);
    assert!(refused[0]["hint"].is_string(), "{}", refused[0]);
    assert_eq!(refused[1]["stop_reason"], "error");

    let answered = served
        .turn(json!({"type": "prompt", "request_id": "r3", "text": "What is my name?", "session": "ada"}))
        .await;
    assert_eq!(the(&answered, "content")["delta"], "Ada.");
    let requests = model.requests().await;
    assert_eq!(requests.len(), 2);
    assert_eq!(roles(&requests[1]), ["system", "user", "assistant", "user"]);
    assert_eq!(served.end().await.code, Some(0));
}

/// Two prompts of one session, the second from another directory: the
/// conversation goes on there with what was said before.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_moved_to_another_directory_goes_on_from_its_file() {
    let session = "roaming";
    let model = Model::start().await;
    model.reply(says("Hello Ada."));
    model.reply(calls(
        "",
        "call_1",
        "run_command",
        json!({"command": "pwd"}),
    ));
    model.reply(says("Ada, and we moved."));
    let sandbox = Sandbox::new();
    let elsewhere = work_dir(&sandbox).join("elsewhere");
    std::fs::create_dir_all(&elsewhere).expect("the other directory");
    let mut served = Served::start(&sandbox, &model).await;

    served
        .turn(json!({
            "type": "prompt", "request_id": "r1", "text": "My name is Ada.", "session": session,
        }))
        .await;
    let moved = served
        .turn(json!({
            "type": "prompt", "request_id": "r2", "text": "What is my name, and where are we?",
            "session": session, "cwd": "elsewhere",
        }))
        .await;
    let shown = elsewhere.canonicalize().expect("the other directory");
    let result = the(&moved, "tool_result")["result"]
        .as_str()
        .expect("a result");
    assert!(
        result.contains(shown.to_string_lossy().as_ref()),
        "{result}"
    );
    let requests = model.requests().await;
    assert_eq!(roles(&requests[1]), ["system", "user", "assistant", "user"]);
    assert_eq!(requests[1]["messages"][1]["content"], "My name is Ada.");
    assert_eq!(requests[1]["messages"][2]["content"], "Hello Ada.");
    assert_eq!(served.end().await.code, Some(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_mcp_server_that_does_not_start_is_a_log_event_not_a_line_on_stdout() {
    let model = Model::start().await;
    model.reply(says("Hi."));
    let sandbox = Sandbox::new();
    sandbox.write_config(
        "mcp_servers:\n  ghost:\n    command: /nonexistent/ghost-server\n  empty:\n    command: \"\"\n",
    );
    let mut served = Served::start(&sandbox, &model).await;

    // 3.x printed `Warning: MCP server "empty" has no command, skipping`
    // on standard output, among the events.
    let ignored = served.next().await;
    assert_eq!(ignored["type"], "log");
    assert_eq!(ignored["level"], "warn");
    let text = ignored["text"].as_str().expect("text");
    assert!(
        text.ends_with("mcp_servers.empty: `command` is missing (ignored)"),
        "{text}"
    );

    let turn = served
        .turn(json!({"type": "prompt", "request_id": "r1", "text": "hi"}))
        .await;
    let notice = the(&turn, "log");
    assert_eq!(notice["level"], "warn");
    let text = notice["text"].as_str().expect("text");
    assert!(
        text.starts_with("MCP server `ghost` did not start: "),
        "{text}"
    );
    assert_eq!(the(&turn, "done")["stop_reason"], "complete");
    let ended = served.end().await;
    assert_eq!(ended.code, Some(0));
    assert_eq!(ended.stderr, "");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_setting_stored_through_the_protocol_holds_for_the_next_prompt() {
    let model = Model::start().await;
    model.reply(says("Hello Ada."));
    model.reply(says("Ada."));
    let sandbox = Sandbox::new();
    let mut served = Served::start(&sandbox, &model).await;

    served
        .turn(json!({"type": "prompt", "request_id": "r1", "text": "My name is Ada.", "session": "ada"}))
        .await;
    assert_eq!(
        served
            .ask(json!({"type": "config_set", "request_id": "s1", "key": "model", "value": " tuned-model "}))
            .await,
        json!({"type": "result", "request_id": "s1", "data": {"key": "model", "value": "tuned-model"}})
    );
    assert_eq!(sandbox.read_config(), "model: tuned-model\n");
    served
        .turn(json!({"type": "prompt", "request_id": "r2", "text": "What is my name?", "session": "ada"}))
        .await;
    // The conversation goes on under the new setting, at the endpoint and
    // with the key the server was started with.
    let requests = model.requests().await;
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["model"], "gpt-6.2-sol");
    assert_eq!(requests[1]["model"], "tuned-model");
    assert_eq!(roles(&requests[1]), ["system", "user", "assistant", "user"]);
    assert_eq!(served.end().await.code, Some(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_models_opinion_of_a_command_comes_only_when_the_prompt_asks_for_it() {
    let model = Model::start().await;
    model.reply(calls(
        "",
        "call_1",
        "run_command",
        json!({"command": "touch created.txt"}),
    ));
    model.reply(says(
        r#"{"score": 2, "level": "safe", "summary": "creates an empty file", "risks": []}"#,
    ));
    model.reply(says("Done."));
    let sandbox = Sandbox::new();
    let mut served = Served::start(&sandbox, &model).await;

    served
        .send(json!({"type": "prompt", "request_id": "r1", "text": "make it", "risk": true}))
        .await;
    let asked = served.until("approval_request").await;
    let question = the(&asked, "approval_request");
    assert_eq!(
        question["risk"],
        json!({"score": 2, "level": "safe", "summary": "creates an empty file", "risks": []})
    );
    // The verdict that counts is still the local one, and it is there.
    assert_eq!(question["policy"]["decision"], "allowed");
    served
        .send(json!({"type": "approval_response", "approval_id": "approval_1", "approved": true}))
        .await;
    let rest = served.until("done").await;
    assert_eq!(the(&rest, "done")["stop_reason"], "complete");
    assert_eq!(model.requests().await.len(), 3);
    assert_eq!(served.end().await.code, Some(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn what_a_tool_read_from_the_machine_is_masked_on_its_way_to_the_client() {
    let model = Model::start().await;
    model.reply(calls(
        "",
        "call_1",
        "read_file",
        json!({"path": "notes.txt"}),
    ));
    model.reply(says("Read."));
    let sandbox = Sandbox::new();
    std::fs::write(
        work_dir(&sandbox).join("notes.txt"),
        format!("deploy with {KEY}\n"),
    )
    .expect("write");
    let mut served = Served::start(&sandbox, &model).await;

    let turn = served
        .turn(json!({"type": "prompt", "request_id": "r1", "text": "read the notes"}))
        .await;
    let result = the(&turn, "tool_result")["result"]
        .as_str()
        .expect("a result");
    assert!(result.contains("deploy with"), "{result}");
    assert!(!result.contains(KEY), "{result}");
    let ended = served.end().await;
    assert_eq!(ended.code, Some(0));
    for event in turn.iter().chain(&ended.rest) {
        assert!(!event.to_string().contains(KEY), "{event}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_in_a_line_longer_than_a_read_is_masked_in_the_live_output() {
    let model = Model::start().await;
    model.reply(calls(
        "",
        "call_1",
        "run_command",
        json!({"command": "cat bundle.min.js"}),
    ));
    model.reply(says("Read."));
    let sandbox = Sandbox::new();
    // One line; the key straddles the end of the first 16 KiB.
    let bundle = format!(
        "{}apiKey='{KEY}';{}",
        "x".repeat(16_370),
        "cf".repeat(5_000)
    );
    std::fs::write(work_dir(&sandbox).join("bundle.min.js"), &bundle).expect("write");
    let mut served = Served::start(&sandbox, &model).await;

    let turn = served
        .turn(json!({"type": "prompt", "request_id": "r1", "text": "show the bundle"}))
        .await;
    let live: String = turn
        .iter()
        .filter(|event| event["type"] == "log" && event["call_id"] == "call_1")
        .map(|event| event["text"].as_str().expect("text"))
        .collect();
    assert!(live.starts_with("xxx"), "{live}");
    assert!(live.contains("apiKey='"), "{live}");
    let secret = &KEY["sk-test-".len()..];
    assert!(!live.contains(secret), "{live}");
    let ended = served.end().await;
    for event in turn.iter().chain(&ended.rest) {
        assert!(!event.to_string().contains(secret), "{event}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn code_to_run_is_shown_in_the_question_and_a_no_keeps_it_from_running() {
    let model = Model::start().await;
    model.reply(calls(
        "",
        "call_1",
        "execute_code",
        json!({"language": "bash", "code": "echo ran > ran.txt"}),
    ));
    model.reply(says("Not run."));
    let sandbox = Sandbox::new();
    let work = work_dir(&sandbox);
    let mut served = Served::start(&sandbox, &model).await;

    served
        .send(json!({"type": "prompt", "request_id": "r1", "text": "run it"}))
        .await;
    let asked = served.until("approval_request").await;
    let question = the(&asked, "approval_request");
    // 3.x showed `bash /tmp/gpterminal-code-<n>.sh` and nothing else.
    assert_eq!(question["kind"], "command");
    assert_eq!(question["action"], "code");
    assert_eq!(question["language"], "bash");
    assert_eq!(question["code"], "echo ran > ran.txt");
    let shown = question["command"].as_str().expect("a text to show");
    assert!(shown.ends_with("\necho ran > ran.txt"), "{shown}");
    assert_eq!(question.get("auto_approve_scope"), None);

    // An answer that approves nothing, with every other member absent.
    served
        .send(json!({"type": "approval_response", "approval_id": "approval_1"}))
        .await;
    let rest = served.until("done").await;
    let result = the(&rest, "tool_result");
    assert_eq!(result["result"], "Code execution rejected by user.");
    assert_eq!(result["status"], "denied");
    assert!(!work.join("ran.txt").exists());
    assert_eq!(served.end().await.code, Some(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_closes_its_end_of_the_output_ends_the_server() {
    let model = Model::start().await;
    let sandbox = Sandbox::new();
    let Served {
        mut child,
        mut stdin,
        events,
    } = Served::start(&sandbox, &model).await;
    drop(events);
    // The answer to this cannot be delivered; 3.x carried on regardless.
    let input = stdin.as_mut().expect("the input is open");
    input
        .write_all(b"{\"type\":\"ping\"}\n")
        .await
        .expect("the server reads its input");
    input.flush().await.expect("flush");

    let exit = tokio::time::timeout(PATIENCE, child.wait())
        .await
        .expect("the server exits")
        .expect("wait for the server");
    assert_eq!(exit.code, Some(0));
}
