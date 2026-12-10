//! Approvals as frames: a tool's question goes out as `approval_request`
//! and the turn waits for the `approval_response` that names it.
//!
//! Nothing here decides anything. Whether a call is asked about is the tool
//! layer's reading of the approval mode and the local policy; the answer is
//! the client's. What this module guarantees is the fail-closed side: a
//! question nobody can answer any more (the input has ended, the turn was
//! cancelled) is answered no.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use gpterminal_agent::approval::{Approval, ApprovalRequest, Approver, MemoryRequest};
use gpterminal_ai::Client;
use gpterminal_ai::assist::{self, Assessment, AssistError, Host};
use gpterminal_core::{Redactor, SystemInfo};
use gpterminal_exec::Verdict;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::protocol::{Event, Policy};
use super::wire::Wire;

/// How long the model gets to assess a command before the question is
/// asked without its opinion: the limit of `risk`.
const RISK_DEADLINE: Duration = Duration::from_secs(90);

/// The approver of every conversation of the connection. At most one prompt
/// runs at a time and its tool calls run one after the other, so at most
/// one question is open; the ids still count up over the whole connection,
/// which keeps a late answer from ever matching a newer question.
pub struct Approvals {
    wire: Wire,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    issued: u64,
    waiting: HashMap<String, oneshot::Sender<Approval>>,
    prompt: Option<Asking>,
    input_ended: bool,
}

/// The prompt whose tool calls may ask.
struct Asking {
    request_id: String,
    redactor: Redactor,
    advisor: Option<Arc<RiskAdvisor>>,
    /// The tool call that is running, by id and name: the one a question
    /// asked now belongs to.
    call: Option<(String, String)>,
    /// The call whose question was still open when the turn was cancelled,
    /// and what that call says when it is declined.
    abandoned: Option<(String, &'static str)>,
}

/// What a question asked now belongs to.
struct Context {
    request_id: String,
    redactor: Redactor,
    advisor: Option<Arc<RiskAdvisor>>,
    call: Option<(String, String)>,
}

impl Approvals {
    pub fn new(wire: Wire) -> Arc<Approvals> {
        Arc::new(Approvals {
            wire,
            state: Mutex::default(),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // Each update is complete before the lock is let go.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// From now until [`end_prompt`](Approvals::end_prompt), questions
    /// belong to the request `request_id`. With an `advisor`, a command to
    /// approve is first put before the model for its opinion.
    pub fn begin_prompt(&self, request_id: &str, redactor: Redactor, advisor: Option<RiskAdvisor>) {
        self.state().prompt = Some(Asking {
            request_id: request_id.to_owned(),
            redactor,
            advisor: advisor.map(Arc::new),
            call: None,
            abandoned: None,
        });
    }

    pub fn end_prompt(&self) {
        self.state().prompt = None;
    }

    pub fn call_started(&self, id: &str, name: &str) {
        if let Some(prompt) = &mut self.state().prompt {
            prompt.call = Some((id.to_owned(), name.to_owned()));
        }
    }

    /// Ends the call `id`. When its question was still open as the turn
    /// was cancelled, returns what the call says when it is declined: 3.x
    /// reported such a call that way, and its clients tell a failed call
    /// from a declined one by that text.
    pub fn call_finished(&self, id: &str) -> Option<&'static str> {
        let mut state = self.state();
        let prompt = state.prompt.as_mut()?;
        if prompt
            .call
            .as_ref()
            .is_some_and(|(running, _)| running == id)
        {
            prompt.call = None;
        }
        prompt
            .abandoned
            .take_if(|(call, _)| call == id)
            .map(|(_, rejection)| rejection)
    }

    /// Hands the client's answer to the question `approval_id`. False when
    /// no such question is open.
    pub fn answer(&self, approval_id: &str, answer: Approval) -> bool {
        match self.state().waiting.remove(approval_id) {
            // The asker may have stopped waiting this very moment; the
            // answer was still one to an open question.
            Some(asker) => {
                let _ = asker.send(answer);
                true
            }
            None => false,
        }
    }

    /// No answer can arrive any more: the open question and every later
    /// one is answered no.
    pub fn end_of_input(&self) {
        let mut state = self.state();
        state.input_ended = true;
        state.waiting.clear();
    }

    /// The prompt that is running and its call, as a question asked now
    /// belongs to them.
    fn context(&self) -> Context {
        let state = self.state();
        let prompt = state.prompt.as_ref();
        Context {
            request_id: prompt
                .map(|prompt| prompt.request_id.clone())
                .unwrap_or_default(),
            redactor: prompt
                .map(|prompt| prompt.redactor.clone())
                .unwrap_or_default(),
            advisor: prompt.and_then(|prompt| prompt.advisor.clone()),
            call: prompt.and_then(|prompt| prompt.call.clone()),
        }
    }

    fn input_ended(&self) -> bool {
        self.state().input_ended
    }

    /// Opens a question about the call `call_id`, under a new id. `None`
    /// once the input has ended.
    fn open_question(
        &self,
        call_id: Option<String>,
        rejection: &'static str,
    ) -> Option<Question<'_>> {
        let mut state = self.state();
        if state.input_ended {
            return None;
        }
        state.issued += 1;
        let id = format!("approval_{}", state.issued);
        let (asker, answer) = oneshot::channel();
        state.waiting.insert(id.clone(), asker);
        Some(Question {
            approvals: self,
            id,
            answer,
            call_id,
            rejection,
            settled: false,
        })
    }

    /// Tells whoever reads the output of a server fed from a pipe why the
    /// call was refused.
    fn refuse_unasked(&self, context: Context) -> Approval {
        self.wire.send(
            Event {
                call_id: context.call.map(|(id, _)| id),
                ..Event::log(
                    "warn",
                    "the input has ended, so this could not be asked about and was refused",
                )
            }
            .for_request(&context.request_id),
        );
        Approval::No
    }
}

/// A question that is open. Dropping it closes the question, whichever way
/// the wait ended.
struct Question<'a> {
    approvals: &'a Approvals,
    id: String,
    answer: oneshot::Receiver<Approval>,
    call_id: Option<String>,
    rejection: &'static str,
    /// Whether an answer came, or the client can no longer give one.
    settled: bool,
}

impl Drop for Question<'_> {
    fn drop(&mut self) {
        let mut state = self.approvals.state();
        state.waiting.remove(&self.id);
        // Left without an answer: the turn was cancelled while it waited.
        if !self.settled
            && let (Some(prompt), Some(call)) = (&mut state.prompt, self.call_id.take())
        {
            prompt.abandoned = Some((call, self.rejection));
        }
    }
}

#[async_trait]
impl Approver for Approvals {
    async fn approve(&self, request: &ApprovalRequest, cancel: &CancellationToken) -> Approval {
        let context = self.context();
        if self.input_ended() {
            return self.refuse_unasked(context);
        }
        let mut event = describe(request, &context.redactor);
        if let (Some(advisor), ApprovalRequest::Command(command)) = (&context.advisor, request) {
            match advisor.assess(command.verdict.command(), cancel).await {
                Ok(assessment) => event.risk = Some(assessment),
                Err(_) if cancel.is_cancelled() => return Approval::No,
                // The opinion is advice; the question is asked without it.
                Err(error) => self.wire.send(
                    Event::log(
                        "warn",
                        context
                            .redactor
                            .redact(&format!("no risk assessment for this command: {error}")),
                    )
                    .for_request(&context.request_id),
                ),
            }
        }
        // The question is opened as it goes out, and not before the
        // assessment, which takes a while: an answer is only ever one to a
        // question the client has been shown.
        let call_id = context.call.as_ref().map(|(id, _)| id.clone());
        let Some(mut question) = self.open_question(call_id, rejection(request)) else {
            return self.refuse_unasked(context);
        };
        event.approval_id = Some(question.id.clone());
        if let Some((id, name)) = context.call {
            event.call_id = Some(id);
            event.name = Some(name);
        }
        self.wire.send(event.for_request(&context.request_id));
        let answer = tokio::select! {
            answer = &mut question.answer => answer.unwrap_or(Approval::No),
            () = cancel.cancelled() => return Approval::No,
        };
        question.settled = true;
        answer
    }
}

/// Asks the model how risky a command is, for a client that requested it
/// with its prompt. The answer is shown beside the policy's verdict and
/// decides nothing: the local policy decides.
pub struct RiskAdvisor {
    client: Client,
    system: SystemInfo,
    interpreter: String,
}

impl RiskAdvisor {
    /// `system` describes the machine with the conversation's directory;
    /// `interpreter` names what runs the conversation's commands.
    pub fn new(client: Client, system: SystemInfo, interpreter: String) -> RiskAdvisor {
        RiskAdvisor {
            client: client.with_deadline(RISK_DEADLINE),
            system,
            interpreter,
        }
    }

    async fn assess(
        &self,
        command: &str,
        cancel: &CancellationToken,
    ) -> Result<Assessment, AssistError> {
        let host = Host {
            system: &self.system,
            interpreter: &self.interpreter,
        };
        assist::assess(&self.client, &host, command, cancel).await
    }
}

/// The `approval_request` for `request`, less the ids.
///
/// `kind` keeps to the two values 3.x clients know how to present: a path
/// with a diff, or one text. Everything 3.x never asked about (code shown
/// as code, MCP calls, memory, private addresses) is such a text, so an
/// older client can still show it and answer; `action` and the members
/// beside it tell a newer one exactly what it is.
///
/// What the model wrote is sent as written: it is what would run. The diff
/// quotes the file on disk and is masked like every other text from there.
fn describe(request: &ApprovalRequest, redactor: &Redactor) -> Event {
    let mut event = Event {
        presentation: Some("command"),
        auto_approve_scope: request.always().map(|scope| scope.describe()),
        ..Event::approval_request(String::new())
    };
    match request {
        ApprovalRequest::Command(request) => {
            event.action = Some("command");
            event.command = Some(request.verdict.command().to_owned());
            event.policy = Some(policy_of(&request.verdict));
            event.cwd = Some(request.cwd.display().to_string());
            event.outside_paths =
                (!request.outside_paths.is_empty()).then(|| request.outside_paths.clone());
        }
        ApprovalRequest::FileWrite(request) => {
            event.presentation = Some("file_write");
            event.action = Some("file_write");
            event.path = Some(request.path.display().to_string());
            event.diff = Some(redactor.redact(&request.diff).into_owned());
            event.sensitive = request.sensitive.map(|sensitive| sensitive.describe());
        }
        ApprovalRequest::Code(request) => {
            event.action = Some("code");
            event.command = Some(format!(
                "{} code, run with {}:\n{}",
                request.language,
                request.program.display(),
                request.source
            ));
            event.language = Some(request.language.clone());
            event.code = Some(request.source.clone());
            event.policy = request.policy.as_ref().map(policy_of);
        }
        ApprovalRequest::Mcp(request) => {
            event.action = Some("mcp_tool");
            event.command = Some(format!(
                "MCP tool {} of server {}, with arguments {}",
                request.tool, request.server, request.arguments
            ));
            event.server = Some(request.server.clone());
        }
        ApprovalRequest::Memory(request) => {
            event.action = Some("memory");
            event.command = Some(match request {
                MemoryRequest::Save { key, value } => format!("Save to memory: {key} = {value}"),
                MemoryRequest::Delete { key } => format!("Delete from memory: {key}"),
            });
        }
        ApprovalRequest::PrivateFetch(request) => {
            event.action = Some("private_fetch");
            event.command = Some(format!(
                "Fetch {}, which reaches the private host {}",
                request.url, request.host
            ));
            event.host = Some(request.host.clone());
        }
    }
    event
}

/// The result of a call that the user declines, in the tool's own words.
/// The first three are the ones 3.x clients know.
fn rejection(request: &ApprovalRequest) -> &'static str {
    match request {
        ApprovalRequest::Command(_) => "Command rejected by user.",
        ApprovalRequest::FileWrite(_) => "Write rejected by user.",
        ApprovalRequest::Code(_) => "Code execution rejected by user.",
        ApprovalRequest::Mcp(_) => "MCP tool call rejected by user.",
        ApprovalRequest::Memory(_) => "Memory change rejected by user.",
        ApprovalRequest::PrivateFetch(_) => "Fetch rejected by user.",
    }
}

fn policy_of(verdict: &Verdict) -> Policy {
    Policy {
        decision: verdict.decision().as_str(),
        reasons: verdict.reasons().to_vec(),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use gpterminal_agent::approval::{
        CodeRequest, CommandRequest, FetchRequest, FileWriteRequest, McpRequest,
    };
    use gpterminal_ai::fake::{FakeProvider, Reply};
    use gpterminal_ai::{AiError, ChatRequest, EventStream, Provider, ProviderKind};
    use gpterminal_core::settings::{Overrides, Settings};
    use gpterminal_core::{Clock, MapEnv, NoUsage, Paths};
    use gpterminal_exec::{Sensitive, classify};
    use serde_json::{Value, json};
    use tokio::sync::{Notify, mpsc};

    use super::*;

    const KEY: &str = "sk-proj-SECRETabcdefghijklmnopqrstuvwxyz0123456789";

    /// A wire whose events arrive on a channel.
    fn wire() -> (Wire, mpsc::UnboundedReceiver<Value>) {
        let (sent, events) = mpsc::unbounded_channel();
        let wire = Wire::through(move |line| {
            let event = serde_json::from_slice(line).expect("an event is JSON");
            sent.send(event).map_err(std::io::Error::other)
        });
        (wire, events)
    }

    fn command(line: &str) -> ApprovalRequest {
        ApprovalRequest::Command(CommandRequest {
            verdict: classify(line),
            cwd: PathBuf::from("/work"),
            outside_paths: Vec::new(),
        })
    }

    fn described(request: &ApprovalRequest) -> Value {
        serde_json::to_value(describe(request, &Redactor::new())).expect("serialises")
    }

    /// Asks `request` on a task of its own and returns the frame it sent.
    async fn asked(
        approvals: &Arc<Approvals>,
        events: &mut mpsc::UnboundedReceiver<Value>,
        request: ApprovalRequest,
        cancel: &CancellationToken,
    ) -> (tokio::task::JoinHandle<Approval>, Value) {
        let (approvals, cancel) = (approvals.clone(), cancel.clone());
        let asking = tokio::spawn(async move { approvals.approve(&request, &cancel).await });
        let frame = events.recv().await.expect("the question is sent");
        (asking, frame)
    }

    #[tokio::test]
    async fn a_question_goes_out_with_its_ids_and_the_answer_comes_back() {
        let (wire, mut events) = wire();
        let approvals = Approvals::new(wire);
        approvals.begin_prompt("r1", Redactor::new(), None);
        approvals.call_started("call_1", "run_command");
        let cancel = CancellationToken::new();

        let (asking, frame) = asked(
            &approvals,
            &mut events,
            command("touch created.txt"),
            &cancel,
        )
        .await;
        assert_eq!(
            frame,
            json!({
                "type": "approval_request",
                "request_id": "r1",
                "call_id": "call_1",
                "name": "run_command",
                "approval_id": "approval_1",
                "kind": "command",
                "command": "touch created.txt",
                "action": "command",
                "policy": {"decision": "allowed", "reasons": []},
                "cwd": "/work",
                "auto_approve_scope": "commands the policy allows, for this session",
            })
        );
        assert!(approvals.answer("approval_1", Approval::Yes));
        assert_eq!(asking.await.expect("joins"), Approval::Yes);
        // The question is closed: a second answer finds nothing.
        assert!(!approvals.answer("approval_1", Approval::Yes));

        let (asking, frame) = asked(&approvals, &mut events, command("touch b"), &cancel).await;
        assert_eq!(frame["approval_id"], "approval_2");
        assert!(!approvals.answer("approval_1", Approval::Yes));
        assert!(approvals.answer("approval_2", Approval::Always));
        assert_eq!(asking.await.expect("joins"), Approval::Always);
    }

    #[tokio::test]
    async fn a_cancelled_turn_takes_its_question_down_as_a_no() {
        let (wire, mut events) = wire();
        let approvals = Approvals::new(wire);
        approvals.begin_prompt("r1", Redactor::new(), None);
        approvals.call_started("call_1", "run_command");
        let cancel = CancellationToken::new();

        let (asking, frame) =
            asked(&approvals, &mut events, command("rm created.txt"), &cancel).await;
        assert_eq!(frame["approval_id"], "approval_1");
        cancel.cancel();
        assert_eq!(asking.await.expect("joins"), Approval::No);
        assert!(!approvals.answer("approval_1", Approval::Yes));
        // The call reads as 3.x reported it: declined.
        assert_eq!(
            approvals.call_finished("call_1"),
            Some("Command rejected by user.")
        );
        assert_eq!(approvals.call_finished("call_1"), None);
    }

    #[tokio::test]
    async fn a_call_whose_question_was_answered_reads_as_what_it_did() {
        let (wire, mut events) = wire();
        let approvals = Approvals::new(wire);
        approvals.begin_prompt("r1", Redactor::new(), None);
        let cancel = CancellationToken::new();
        let write = || {
            ApprovalRequest::FileWrite(FileWriteRequest {
                path: PathBuf::from("a.txt"),
                before: None,
                after: "x".into(),
                diff: "+x".into(),
                sensitive: None,
            })
        };

        approvals.call_started("call_1", "write_file");
        let (asking, _) = asked(&approvals, &mut events, write(), &cancel).await;
        approvals.answer("approval_1", Approval::No);
        assert_eq!(asking.await.expect("joins"), Approval::No);
        assert_eq!(approvals.call_finished("call_1"), None);

        // Cancelled while open, a write reads as a declined write.
        approvals.call_started("call_2", "write_file");
        let (asking, _) = asked(&approvals, &mut events, write(), &cancel).await;
        cancel.cancel();
        assert_eq!(asking.await.expect("joins"), Approval::No);
        assert_eq!(approvals.call_finished("call_1"), None);
        assert_eq!(
            approvals.call_finished("call_2"),
            Some("Write rejected by user.")
        );
    }

    #[tokio::test]
    async fn once_the_input_has_ended_every_question_is_answered_no() {
        let (wire, mut events) = wire();
        let approvals = Approvals::new(wire);
        approvals.begin_prompt("r1", Redactor::new(), None);
        let cancel = CancellationToken::new();

        let (asking, _) = asked(&approvals, &mut events, command("touch a"), &cancel).await;
        approvals.end_of_input();
        assert_eq!(asking.await.expect("joins"), Approval::No);

        // A later question is not sent; the client is told what became of
        // the call instead.
        approvals.call_started("call_2", "run_command");
        assert_eq!(
            approvals.approve(&command("touch b"), &cancel).await,
            Approval::No
        );
        assert_eq!(
            events.try_recv().expect("a log"),
            json!({
                "type": "log",
                "request_id": "r1",
                "level": "warn",
                "text": "the input has ended, so this could not be asked about and was refused",
                "call_id": "call_2",
            })
        );
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_question_names_the_call_that_is_running_and_no_call_that_has_ended() {
        let (wire, mut events) = wire();
        let approvals = Approvals::new(wire);
        approvals.begin_prompt("", Redactor::new(), None);
        approvals.call_started("call_1", "read_file");
        approvals.call_finished("call_1");
        let cancel = CancellationToken::new();

        let (asking, frame) = asked(&approvals, &mut events, command("touch a"), &cancel).await;
        assert_eq!(frame.get("call_id"), None);
        assert_eq!(frame.get("name"), None);
        // The prompt had no request id, so neither has the question.
        assert_eq!(frame.get("request_id"), None);
        approvals.answer("approval_1", Approval::No);
        assert_eq!(asking.await.expect("joins"), Approval::No);
    }

    #[test]
    fn a_command_the_policy_wants_confirmed_says_why_and_offers_no_standing_approval() {
        let frame = described(&ApprovalRequest::Command(CommandRequest {
            verdict: classify("sudo rm -r /opt/tool"),
            cwd: PathBuf::from("/work"),
            outside_paths: vec!["/opt/tool".into()],
        }));
        assert_eq!(frame["policy"]["decision"], "needs_confirm");
        assert!(
            !frame["policy"]["reasons"]
                .as_array()
                .expect("reasons")
                .is_empty()
        );
        assert_eq!(frame["outside_paths"], json!(["/opt/tool"]));
        assert_eq!(frame.get("auto_approve_scope"), None);
    }

    #[test]
    fn a_file_write_keeps_the_3x_shape_and_masks_what_the_diff_quotes() {
        let diff = format!(
            "diff --git a/.env b/.env\n--- a/.env\n+++ b/.env\n@@ -1 +1,2 @@\n OPENAI_API_KEY={KEY}\n+DEBUG=1\n"
        );
        let request = ApprovalRequest::FileWrite(FileWriteRequest {
            path: PathBuf::from(".env"),
            before: Some(format!("OPENAI_API_KEY={KEY}\n")),
            after: format!("OPENAI_API_KEY={KEY}\nDEBUG=1\n"),
            diff,
            sensitive: Some(Sensitive::EnvFile),
        });
        let frame = described(&request);
        assert_eq!(frame["kind"], "file_write");
        assert_eq!(frame["action"], "file_write");
        assert_eq!(frame["path"], ".env");
        assert_eq!(frame["sensitive"], "an environment file");
        assert_eq!(frame.get("auto_approve_scope"), None);
        let diff = frame["diff"].as_str().expect("a diff");
        assert!(diff.contains("+DEBUG=1"), "{diff}");
        assert!(!diff.contains("SECRET"), "{diff}");
        // Neither the old nor the new content travels beside the diff.
        assert!(!frame.to_string().contains("SECRET"));

        let plain = described(&ApprovalRequest::FileWrite(FileWriteRequest {
            path: PathBuf::from("a.txt"),
            before: None,
            after: "hello\n".into(),
            diff: "--- /dev/null\n+++ b/a.txt\n@@ -0,0 +1 @@\n+hello\n".into(),
            sensitive: None,
        }));
        assert_eq!(plain["auto_approve_scope"], "file writes, for this session");
        assert_eq!(plain.get("sensitive"), None);
    }

    #[test]
    fn code_is_shown_as_code_to_old_and_new_clients_alike() {
        let frame = described(&ApprovalRequest::Code(CodeRequest {
            language: "python".into(),
            source: "print('hi')\n".into(),
            program: PathBuf::from("/usr/bin/python3"),
            policy: None,
        }));
        assert_eq!(frame["kind"], "command");
        assert_eq!(frame["action"], "code");
        assert_eq!(
            frame["command"],
            "python code, run with /usr/bin/python3:\nprint('hi')\n"
        );
        assert_eq!(frame["language"], "python");
        assert_eq!(frame["code"], "print('hi')\n");
        assert_eq!(frame.get("policy"), None);
        assert_eq!(frame.get("auto_approve_scope"), None);

        let script = described(&ApprovalRequest::Code(CodeRequest {
            language: "bash".into(),
            source: "sudo make install\n".into(),
            program: PathBuf::from("/bin/bash"),
            policy: Some(classify("sudo make install")),
        }));
        assert_eq!(script["policy"]["decision"], "needs_confirm");
    }

    #[test]
    fn what_3x_never_asked_about_is_one_text_with_its_action_named() {
        let mcp = described(&ApprovalRequest::Mcp(McpRequest {
            tool: "create_issue".into(),
            server: "tracker".into(),
            arguments: json!({"title": "Crash on start"}),
        }));
        assert_eq!(mcp["kind"], "command");
        assert_eq!(mcp["action"], "mcp_tool");
        assert_eq!(mcp["server"], "tracker");
        assert_eq!(
            mcp["command"],
            r#"MCP tool create_issue of server tracker, with arguments {"title":"Crash on start"}"#
        );
        assert_eq!(
            mcp["auto_approve_scope"],
            "the tool create_issue, for this session"
        );

        let save = described(&ApprovalRequest::Memory(MemoryRequest::Save {
            key: "deploy".into(),
            value: "staging first".into(),
        }));
        assert_eq!(save["action"], "memory");
        assert_eq!(save["command"], "Save to memory: deploy = staging first");
        let delete = described(&ApprovalRequest::Memory(MemoryRequest::Delete {
            key: "deploy".into(),
        }));
        assert_eq!(delete["command"], "Delete from memory: deploy");

        let fetch = described(&ApprovalRequest::PrivateFetch(FetchRequest {
            url: "http://intranet.example/admin".into(),
            host: "10.0.0.7".into(),
        }));
        assert_eq!(fetch["kind"], "command");
        assert_eq!(fetch["action"], "private_fetch");
        assert_eq!(fetch["host"], "10.0.0.7");
        assert_eq!(
            fetch["command"],
            "Fetch http://intranet.example/admin, which reaches the private host 10.0.0.7"
        );
        assert_eq!(fetch.get("auto_approve_scope"), None);
    }

    fn advisor(provider: impl Provider + 'static) -> RiskAdvisor {
        let home = tempfile::tempdir().expect("tempdir");
        let paths = Paths::at(home.path());
        let env = MapEnv::new();
        let settings = Settings::load(&paths, &env, &Overrides::default()).expect("settings");
        let system = SystemInfo::detect(&paths, &env, &Clock::system(), home.path());
        RiskAdvisor::new(
            Client::new(Arc::new(provider), &settings, Arc::new(NoUsage)),
            system,
            "bash".into(),
        )
    }

    #[tokio::test]
    async fn a_requested_risk_assessment_rides_on_the_question_for_a_command() {
        let fake = FakeProvider::new();
        fake.reply(Reply::new().text(
            r#"{"score": 2, "level": "safe", "summary": "creates an empty file", "risks": []}"#,
        ));
        let (wire, mut events) = wire();
        let approvals = Approvals::new(wire);
        approvals.begin_prompt("r1", Redactor::new(), Some(advisor(fake.clone())));
        let cancel = CancellationToken::new();

        let (asking, frame) = asked(
            &approvals,
            &mut events,
            command("touch created.txt"),
            &cancel,
        )
        .await;
        assert_eq!(
            frame["risk"],
            json!({"score": 2, "level": "safe", "summary": "creates an empty file", "risks": []})
        );
        approvals.answer("approval_1", Approval::Yes);
        assert_eq!(asking.await.expect("joins"), Approval::Yes);

        // Only a command is put before the model.
        let write = ApprovalRequest::FileWrite(FileWriteRequest {
            path: PathBuf::from("a.txt"),
            before: None,
            after: "x".into(),
            diff: "+x".into(),
            sensitive: None,
        });
        let (asking, frame) = asked(&approvals, &mut events, write, &cancel).await;
        assert_eq!(frame.get("risk"), None);
        approvals.answer("approval_2", Approval::No);
        assert_eq!(asking.await.expect("joins"), Approval::No);
        assert_eq!(fake.requests().len(), 1);
    }

    /// A provider that says when it is asked and answers only once the
    /// test lets it.
    struct Gated {
        asked: Arc<Notify>,
        answer: Arc<Notify>,
        script: FakeProvider,
    }

    #[async_trait]
    impl Provider for Gated {
        fn kind(&self) -> ProviderKind {
            self.script.kind()
        }

        async fn stream(
            &self,
            request: &ChatRequest,
            cancel: CancellationToken,
        ) -> Result<EventStream, AiError> {
            self.asked.notify_one();
            self.answer.notified().await;
            self.script.stream(request, cancel).await
        }

        async fn list_models(&self) -> Result<Vec<String>, AiError> {
            self.script.list_models().await
        }
    }

    #[tokio::test]
    async fn an_answer_sent_while_the_model_assesses_the_command_answers_nothing() {
        let script = FakeProvider::new();
        script.reply(Reply::new().text(
            r#"{"score": 9, "level": "danger", "summary": "deletes the work", "risks": []}"#,
        ));
        let (asked, answer) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let provider = Gated {
            asked: asked.clone(),
            answer: answer.clone(),
            script,
        };
        let (wire, mut events) = wire();
        let approvals = Approvals::new(wire);
        approvals.begin_prompt("r1", Redactor::new(), Some(advisor(provider)));
        let cancel = CancellationToken::new();

        let request = command("rm -r work");
        let asking = {
            let (approvals, cancel) = (approvals.clone(), cancel.clone());
            tokio::spawn(async move { approvals.approve(&request, &cancel).await })
        };
        asked.notified().await;
        // The id a client would guess for the coming question.
        assert!(!approvals.answer("approval_1", Approval::Yes));
        assert!(events.try_recv().is_err(), "nothing was asked yet");

        answer.notify_one();
        let frame = events.recv().await.expect("the question is sent");
        assert_eq!(frame["approval_id"], "approval_1");
        assert_eq!(frame["risk"]["level"], "danger");
        // The early yes decided nothing: the question waits for its answer.
        assert!(approvals.answer("approval_1", Approval::No));
        assert_eq!(asking.await.expect("joins"), Approval::No);
    }

    #[tokio::test]
    async fn a_failed_risk_assessment_is_logged_and_the_question_still_asked() {
        let fake = FakeProvider::new();
        // Not an error the client would try again.
        fake.reply(Reply::failure(AiError::InvalidRequest {
            message: "the model does not exist".into(),
        }));
        let (wire, mut events) = wire();
        let approvals = Approvals::new(wire);
        approvals.begin_prompt("r1", Redactor::new(), Some(advisor(fake.clone())));
        let cancel = CancellationToken::new();

        let (asking, log) = asked(&approvals, &mut events, command("touch a"), &cancel).await;
        assert_eq!(log["type"], "log");
        assert_eq!(log["level"], "warn");
        assert_eq!(log["request_id"], "r1");
        let text = log["text"].as_str().expect("text");
        assert!(
            text.starts_with("no risk assessment for this command: "),
            "{text}"
        );
        let question = events.recv().await.expect("the question follows");
        assert_eq!(question["type"], "approval_request");
        assert_eq!(question.get("risk"), None);
        approvals.answer("approval_1", Approval::Yes);
        assert_eq!(asking.await.expect("joins"), Approval::Yes);
    }
}
