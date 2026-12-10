//! `chat`, `code`, `agent`, `resume` and template runs, as a script runs
//! them: no terminal, a provider that speaks the chat completions wire
//! format, and a working directory of the test's own.

use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use crate::support::{Finished, Sandbox, finish};

const KEY: &str = "sk-test-0123456789abcdefghij";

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
        Model { server, script }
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
            .map(|request| request.body_json().expect("a JSON body"))
            .collect()
    }
}

/// One streamed chat completion in the wire format of the Chat Completions
/// API: the deltas, the finish reason and the usage chunk.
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

/// An answer that calls one tool.
fn calls(name: &str, arguments: Value) -> ResponseTemplate {
    completion(
        &[json!({"tool_calls": [{
            "index": 0,
            "id": "call-1",
            "type": "function",
            "function": {"name": name, "arguments": arguments.to_string()},
        }]})],
        "tool_calls",
    )
}

/// The working directory, beside the state directory.
fn work_dir(sandbox: &Sandbox) -> PathBuf {
    let dir = sandbox.config_dir().with_file_name("work");
    fs::create_dir_all(&dir).expect("the working directory");
    dir
}

/// The binary with `args` in the working directory, talking to `model`.
fn command(sandbox: &Sandbox, model: &Model, args: &[&str]) -> assert_cmd::Command {
    let mut command = sandbox.run(args);
    command
        .current_dir(work_dir(sandbox))
        .env("OPENAI_API_BASE_URL", format!("{}/v1", model.server.uri()))
        .env("OPENAI_API_KEY", KEY)
        .env("GPTERMINAL_MODEL", "test-model");
    command
}

/// Runs the binary off the async threads, which the mock server needs.
async fn run(mut command: assert_cmd::Command) -> Finished {
    tokio::task::spawn_blocking(move || finish(&mut command))
        .await
        .expect("the run does not panic")
}

/// The text of each message of a request, by role.
fn messages(request: &Value) -> Vec<(String, String)> {
    request["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .map(|message| {
            (
                message["role"].as_str().unwrap_or_default().to_owned(),
                message["content"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect()
}

fn tool_names(request: &Value) -> Vec<String> {
    request["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn session_file(sandbox: &Sandbox, name: &str) -> PathBuf {
    sandbox
        .config_dir()
        .join("sessions")
        .join(format!("{name}.json"))
}

fn write_session(sandbox: &Sandbox, name: &str, json: &str) {
    let file = session_file(sandbox, name);
    fs::create_dir_all(file.parent().expect("the sessions directory")).expect("mkdir");
    fs::write(file, json).expect("write the session");
}

fn read_session(sandbox: &Sandbox, name: &str) -> Value {
    serde_json::from_slice(&fs::read(session_file(sandbox, name)).expect("the session file"))
        .expect("a JSON session")
}

#[tokio::test(flavor = "multi_thread")]
async fn chat_answers_once_on_stdout_with_piped_input_as_material() {
    let sandbox = Sandbox::new();
    let model = Model::start().await;
    model.reply(says("The disk is full."));
    let mut asked = command(&sandbox, &model, &["chat", "what", "fails?"]);
    asked.write_stdin("write error: no space left on device\n");
    let ran = run(asked).await;

    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert_eq!(ran.stdout, "The disk is full.\n");
    assert!(ran.stderr.contains("test-model"), "{}", ran.stderr);
    let requests = model.requests().await;
    let sent = messages(&requests[0]);
    assert_eq!(sent[0].0, "system");
    assert_eq!(
        sent[1],
        (
            "user".to_owned(),
            "what fails?\n\nPiped stdin:\n```text\nwrite error: no space left on device\n```"
                .to_owned()
        )
    );
    // A question asked once is not the conversation `chat` continues.
    assert!(!sandbox.config_dir().join("chat_history.json").exists());

    let nothing = run(command(&sandbox, &model, &["chat"])).await;
    assert_eq!(nothing.code, Some(2));
    assert!(
        nothing.stderr.starts_with("Error: nothing to ask: "),
        "{}",
        nothing.stderr
    );
    assert_eq!(model.requests().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_named_chat_goes_on_and_a_session_of_another_kind_is_never_replaced() {
    let sandbox = Sandbox::new();
    let model = Model::start().await;
    model.reply(says("Noted: blue."));
    model.reply(says("You said blue."));
    let first = run(command(
        &sandbox,
        &model,
        &["chat", "--session", "colours", "remember blue"],
    ))
    .await;
    assert_eq!(first.code, Some(0), "{}", first.stderr);
    let second = run(command(
        &sandbox,
        &model,
        &["chat", "--session", "colours", "which colour?"],
    ))
    .await;
    assert_eq!(second.code, Some(0), "{}", second.stderr);
    assert_eq!(second.stdout, "You said blue.\n");

    let requests = model.requests().await;
    let roles_and_text: Vec<(String, String)> =
        messages(&requests[1]).into_iter().skip(1).collect();
    assert_eq!(
        roles_and_text,
        [
            ("user".to_owned(), "remember blue".to_owned()),
            ("assistant".to_owned(), "Noted: blue.".to_owned()),
            ("user".to_owned(), "which colour?".to_owned()),
        ]
    );
    let saved = read_session(&sandbox, "colours");
    assert_eq!(saved["kind"], "chat");
    assert_eq!(
        saved["chat"]["transcript"].as_array().map(Vec::len),
        Some(4)
    );

    let agent_run = r#"{"kind":"agent","name":"busy","agent":{"objective":"x","messages":[],"cwd":"/","auto_approve":false,"completed":false,"summary":"","step_count":0}}"#;
    write_session(&sandbox, "busy", agent_run);
    let refused = run(command(
        &sandbox,
        &model,
        &["chat", "--session", "busy", "hello"],
    ))
    .await;
    assert_eq!(refused.code, Some(1));
    assert!(refused.stderr.contains("agent"), "{}", refused.stderr);
    assert_eq!(
        fs::read_to_string(session_file(&sandbox, "busy")).expect("read"),
        agent_run
    );
    assert_eq!(model.requests().await.len(), 2, "nothing was sent");
}

#[tokio::test(flavor = "multi_thread")]
async fn one_shot_chat_declines_what_nobody_approves_and_yes_never_runs_a_denied_command() {
    let sandbox = Sandbox::new();
    let model = Model::start().await;
    let notes = work_dir(&sandbox).join("notes.txt");
    let write = json!({"path": "notes.txt", "content": "hello\n"});

    model.reply(calls("write_file", write.clone()));
    model.reply(says("I could not write it."));
    let unanswered = run(command(&sandbox, &model, &["chat", "write the notes"])).await;
    assert_eq!(unanswered.code, Some(0), "{}", unanswered.stderr);
    assert!(!notes.exists());
    assert!(
        unanswered
            .stderr
            .contains("1 request was declined: there is no terminal to ask on"),
        "{}",
        unanswered.stderr
    );

    model.reply(calls("write_file", write));
    model.reply(says("Written."));
    let approved = run(command(
        &sandbox,
        &model,
        &["chat", "--yes", "write the notes"],
    ))
    .await;
    assert_eq!(approved.code, Some(0), "{}", approved.stderr);
    assert_eq!(fs::read_to_string(&notes).expect("written"), "hello\n");

    model.reply(calls("run_command", json!({"command": "shutdown -h now"})));
    model.reply(says("It was blocked."));
    let denied = run(command(&sandbox, &model, &["chat", "--yes", "turn it off"])).await;
    assert_eq!(denied.code, Some(0), "{}", denied.stderr);
    let requests = model.requests().await;
    let told = &messages(requests.last().expect("a request"))
        .last()
        .expect("the tool result")
        .1
        .clone();
    assert!(told.starts_with("Error: "), "{told}");
    assert!(told.contains("policy"), "{told}");

    // In plan mode nothing that writes is even offered.
    model.reply(says("Here is how."));
    let planned = run(command(
        &sandbox,
        &model,
        &["chat", "--approval", "plan", "how would you do it?"],
    ))
    .await;
    assert_eq!(planned.code, Some(0), "{}", planned.stderr);
    let requests = model.requests().await;
    let offered = tool_names(requests.last().expect("a request"));
    assert!(offered.contains(&"read_file".to_owned()), "{offered:?}");
    assert!(!offered.contains(&"write_file".to_owned()), "{offered:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_cut_at_the_token_limit_is_no_success() {
    let sandbox = Sandbox::new();
    let model = Model::start().await;
    model.reply(completion(
        &[json!({"content": "The first half"})],
        "length",
    ));
    let cut = run(command(&sandbox, &model, &["chat", "tell me everything"])).await;
    assert_eq!(cut.code, Some(1));
    assert_eq!(cut.stdout, "The first half\n");
    assert!(
        cut.stderr.contains("output cut at the token limit"),
        "{}",
        cut.stderr
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn code_takes_one_message_a_line_from_a_pipe() {
    let sandbox = Sandbox::new();
    let model = Model::start().await;
    model.reply(says("One."));
    model.reply(says("Two."));
    let mut piped = command(&sandbox, &model, &["code"]);
    piped.write_stdin("first message\n/effort high\nsecond \\\nmessage\r\n");
    let ran = run(piped).await;

    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert_eq!(ran.stdout, "One.\nTwo.\n");
    assert!(
        ran.stderr.contains("effort set to high for this session"),
        "{}",
        ran.stderr
    );
    let requests = model.requests().await;
    assert_eq!(requests.len(), 2);
    assert_eq!(
        messages(&requests[1]).last().expect("a message").1,
        "second \nmessage"
    );
    // What a script sends is not kept for recall.
    assert!(!sandbox.config_dir().join("history_code").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_run_that_stops_for_an_approval_is_resumed_to_its_end() {
    let sandbox = Sandbox::new();
    let model = Model::start().await;
    model.reply(calls(
        "write_file",
        json!({"path": "notes.txt", "content": "tidy\n"}),
    ));
    let stopped = run(command(
        &sandbox,
        &model,
        &["agent", "--session", "tidy", "tidy", "the", "notes"],
    ))
    .await;
    assert_eq!(stopped.code, Some(1));
    assert!(
        stopped
            .stderr
            .contains("stopped: an approval was needed and there is no terminal to ask on"),
        "{}",
        stopped.stderr
    );
    assert!(
        stopped
            .stderr
            .contains("continue it with `gpterminal resume tidy`"),
        "{}",
        stopped.stderr
    );
    let saved = read_session(&sandbox, "tidy");
    assert_eq!(saved["kind"], "agent");
    assert_eq!(saved["agent"]["completed"], false);
    assert_eq!(saved["agent"]["objective"], "tidy the notes");

    let again = run(command(
        &sandbox,
        &model,
        &["agent", "--session", "tidy", "something else"],
    ))
    .await;
    assert_eq!(again.code, Some(1));
    assert!(
        again
            .stderr
            .starts_with("Error: session \"tidy\" holds an agent run that is not finished"),
        "{}",
        again.stderr
    );

    model.reply(says("The notes were tidy already."));
    let resumed = run(command(&sandbox, &model, &["resume", "tidy"])).await;
    assert_eq!(resumed.code, Some(0), "{}", resumed.stderr);
    assert_eq!(resumed.stdout, "The notes were tidy already.\n");
    assert!(
        resumed.stderr.contains("resuming tidy: tidy the notes"),
        "{}",
        resumed.stderr
    );
    let saved = read_session(&sandbox, "tidy");
    assert_eq!(saved["agent"]["completed"], true);
    assert_eq!(saved["agent"]["summary"], "The notes were tidy already.");
    let usage: Value = serde_json::from_slice(
        &fs::read(sandbox.config_dir().join("usage.json")).expect("usage is recorded"),
    )
    .expect("JSON");
    assert!(
        usage["command_usage"]["agent"]["count"].as_u64() >= Some(2),
        "a resumed run counts as the agent's: {usage}"
    );

    let shown = run(command(&sandbox, &model, &["resume", "tidy"])).await;
    assert_eq!(shown.code, Some(0), "{}", shown.stderr);
    assert_eq!(shown.stdout, "The notes were tidy already.\n");
    assert!(
        shown
            .stderr
            .contains("the run saved as tidy is complete; its summary:"),
        "{}",
        shown.stderr
    );

    // A finished run makes way for the next one under its name, as 3.x's
    // did.
    model.reply(says("Sorted."));
    let next = run(command(
        &sandbox,
        &model,
        &["agent", "--session", "tidy", "sort", "the", "notes"],
    ))
    .await;
    assert_eq!(next.code, Some(0), "{}", next.stderr);
    let saved = read_session(&sandbox, "tidy");
    assert_eq!(saved["agent"]["objective"], "sort the notes");
    assert_eq!(saved["agent"]["summary"], "Sorted.");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_plan_needs_an_answer_and_yes_gives_it() {
    let sandbox = Sandbox::new();
    let model = Model::start().await;
    model.reply(says("1. Read the notes.\n2. Sort them."));
    let declined = run(command(
        &sandbox,
        &model,
        &["agent", "--plan", "sort the notes"],
    ))
    .await;
    assert_eq!(declined.code, Some(1));
    assert_eq!(declined.stdout, "1. Read the notes.\n2. Sort them.\n");
    assert!(
        declined.stderr.contains("Carry out this plan?  no"),
        "{}",
        declined.stderr
    );
    assert_eq!(model.requests().await.len(), 1, "nothing was carried out");

    model.reply(says("1. Read the notes.\n2. Sort them."));
    model.reply(says("Sorted."));
    let approved = run(command(
        &sandbox,
        &model,
        &["agent", "--plan", "--yes", "sort the notes"],
    ))
    .await;
    assert_eq!(approved.code, Some(0), "{}", approved.stderr);
    assert!(
        approved
            .stderr
            .contains("Carry out this plan?  yes (`--yes`)"),
        "{}",
        approved.stderr
    );
    let requests = model.requests().await;
    let last = messages(requests.last().expect("a request"));
    assert_eq!(
        last.last().expect("a message").1,
        "The plan is approved. Carry it out now, step by step."
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn resume_hands_a_3x_gptdo_run_to_gptdo() {
    let sandbox = Sandbox::new();
    let model = Model::start().await;
    write_session(
        &sandbox,
        "deploy",
        r#"{"kind":"gptdo","name":"deploy","updated_at":"2026-12-01T10:00:00.123456Z",
            "gptdo":{"request":"deploy staging","messages":[{"role":"system","content":"You are GPTerminal"},
                     {"role":"user","content":"deploy staging"},{"role":"assistant","content":"Done."}],
                     "cwd":"/","auto_approve":false,"completed":true,"summary":"Staging is deployed."}}"#,
    );
    let done = run(command(&sandbox, &model, &["resume", "deploy"])).await;
    assert_eq!(done.code, Some(0), "{}", done.stderr);
    assert_eq!(done.stdout, "Staging is deployed.\n");
    assert!(
        done.stderr
            .contains("the run saved as deploy is complete; its summary:"),
        "{}",
        done.stderr
    );

    let unfinished = r#"{"kind":"gptdo","name":"half","updated_at":"2026-12-01T10:00:00Z",
        "gptdo":{"request":"clean up","messages":[{"role":"user","content":"clean up"}],
                 "cwd":"/","auto_approve":false,"completed":false,"summary":""}}"#;
    write_session(&sandbox, "half", unfinished);
    let asks = run(command(&sandbox, &model, &["resume", "half"])).await;
    assert_eq!(asks.code, Some(1));
    assert!(
        asks.stderr
            .contains("there is no terminal to approve commands on"),
        "{}",
        asks.stderr
    );
    assert_eq!(
        fs::read_to_string(session_file(&sandbox, "half")).expect("read"),
        unfinished
    );
    assert!(model.requests().await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn resume_exports_a_session_masked_and_needs_a_name_without_a_terminal() {
    let sandbox = Sandbox::new();
    let model = Model::start().await;
    write_session(
        &sandbox,
        "keys",
        &format!(
            r#"{{"kind":"chat","name":"keys","chat":{{"transcript":[{{"role":"user","content":"my key is {KEY}","timestamp":"10:00"}}],"history":[]}}}}"#
        ),
    );
    let exported = run(command(&sandbox, &model, &["resume", "keys", "--export"])).await;
    assert_eq!(exported.code, Some(0), "{}", exported.stderr);
    let document: Value = serde_json::from_str(&exported.stdout).expect("valid JSON");
    assert_eq!(document["kind"], "chat");
    let said = document["chat"]["transcript"][0]["content"]
        .as_str()
        .expect("text");
    assert!(!said.contains(KEY), "{said}");
    assert!(said.starts_with("my key is "), "{said}");

    let unnamed = run(command(&sandbox, &model, &["resume"])).await;
    assert_eq!(unnamed.code, Some(2));
    assert!(
        unnamed
            .stderr
            .starts_with("Error: name the session to continue"),
        "{}",
        unnamed.stderr
    );

    let chat = run(command(&sandbox, &model, &["resume", "keys"])).await;
    assert_eq!(chat.code, Some(1));
    assert!(
        chat.stderr
            .contains("`gpterminal chat --session keys \"message\"`"),
        "{}",
        chat.stderr
    );
    assert!(model.requests().await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_template_runs_with_its_variables_its_input_and_its_tools() {
    let sandbox = Sandbox::new();
    let model = Model::start().await;
    sandbox.write_template(
        "explain.yaml",
        "system_prompt: \"Explain for {{audience}} in a {{style}} way.\"\n\
         input_mode: args+stdin\n\
         variables:\n  audience: developers\n  style: short\n\
         use_tools: true\n",
    );
    sandbox.write_template(
        "tldr.yaml",
        "system_prompt: Summarise.\ninput_mode: args\nstream: false\n",
    );
    model.reply(says("Recursion is ..."));
    model.reply(says("Short."));

    let mut explained = command(
        &sandbox,
        &model,
        &["explain", "--var-audience", "kids", "recursion"],
    );
    explained.write_stdin("fn f() { f() }\n");
    let ran = run(explained).await;
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert_eq!(ran.stdout, "Recursion is ...\n");

    let mut summarised = command(
        &sandbox,
        &model,
        &["template", "run", "tldr", "a", "long", "text"],
    );
    summarised.write_stdin("ignored: the template takes its words only\n");
    let ran = run(summarised).await;
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);

    let requests = model.requests().await;
    let explain = messages(&requests[0]);
    assert!(
        explain[0].1.starts_with("Explain for kids in a short way."),
        "{}",
        explain[0].1
    );
    assert_eq!(
        explain[1].1,
        "recursion\n\nPiped stdin:\n```text\nfn f() { f() }\n```"
    );
    let offered = tool_names(&requests[0]);
    assert!(offered.contains(&"read_file".to_owned()), "{offered:?}");
    assert!(!offered.contains(&"write_file".to_owned()), "{offered:?}");

    let tldr = messages(&requests[1]);
    assert!(tldr[0].1.starts_with("Summarise."), "{}", tldr[0].1);
    assert_eq!(tldr[1].1, "a long text");
    assert!(tool_names(&requests[1]).is_empty());
    let usage: Value = serde_json::from_slice(
        &fs::read(sandbox.config_dir().join("usage.json")).expect("usage is recorded"),
    )
    .expect("JSON");
    assert!(
        usage["command_usage"]["template:explain"].is_object(),
        "{usage}"
    );
}
