//! The tools driven through the `Toolbox` seam, as the runner drives them.

#[cfg(unix)]
mod commands;
mod files;
mod services;
mod writes;

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use gpterminal_ai::ToolCall;
use gpterminal_core::env::MapEnv;
use gpterminal_core::paths::Paths;
use gpterminal_core::settings::{ApprovalMode, Overrides, Settings};
use gpterminal_exec::Workspace;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{Call, Tools, lock};
use crate::approval::{Action, AlwaysScope, Approval, ApprovalRequest, Approver, MemoryRequest};
use crate::toolbox::{ToolOutcome, ToolProgress, ToolStatus, Toolbox};

/// Answers approval requests from a script and keeps what it was asked.
/// A request the script has no answer for is refused, as a front end
/// without a terminal would.
#[derive(Default)]
struct ScriptedApprover {
    answers: Mutex<VecDeque<Approval>>,
    requests: Mutex<Vec<ApprovalRequest>>,
    /// Runs while a request is pending: what happens on the machine while
    /// the user thinks.
    meanwhile: Mutex<Option<Box<dyn FnMut() + Send>>>,
    /// The prompt stays open: nobody answers it.
    unanswered: AtomicBool,
}

#[async_trait]
impl Approver for ScriptedApprover {
    async fn approve(&self, request: &ApprovalRequest, _cancel: &CancellationToken) -> Approval {
        lock(&self.requests).push(request.clone());
        if let Some(meanwhile) = lock(&self.meanwhile).as_mut() {
            meanwhile();
        }
        if self.unanswered.load(Ordering::Relaxed) {
            std::future::pending::<()>().await;
        }
        lock(&self.answers).pop_front().unwrap_or(Approval::No)
    }
}

/// Keeps what a tool reports while it runs.
#[derive(Default)]
struct Recorder {
    output: Mutex<String>,
    notices: Mutex<Vec<String>>,
    /// Cancelled as soon as the first output arrives.
    cancel_on_output: Option<CancellationToken>,
    /// Cancelled as soon as a notice arrives.
    cancel_on_notice: Option<CancellationToken>,
}

impl ToolProgress for Recorder {
    fn output(&self, _call_id: &str, chunk: &str) {
        lock(&self.output).push_str(chunk);
        if let Some(cancel) = &self.cancel_on_output {
            cancel.cancel();
        }
    }

    fn notice(&self, _call_id: &str, text: &str) {
        lock(&self.notices).push(text.to_owned());
        if let Some(cancel) = &self.cancel_on_notice {
            cancel.cancel();
        }
    }
}

/// A workspace in a temporary directory, a state directory beside it, and
/// the tools of a session in it.
struct Fixture {
    /// Held so that the directory lives as long as the tools that work in
    /// it; they know it by its resolved path.
    _workspace: tempfile::TempDir,
    state: tempfile::TempDir,
    approver: Arc<ScriptedApprover>,
    tools: Tools,
}

impl Fixture {
    fn new() -> Fixture {
        Fixture::configured("", MapEnv::new(), |tools| tools)
    }

    /// With `config` as the content of `config.yaml` and `env` on top of a
    /// POSIX shell as `$SHELL`.
    fn configured(config: &str, env: MapEnv, adapt: impl FnOnce(Tools) -> Tools) -> Fixture {
        let workspace = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        if !config.is_empty() {
            fs::write(state.path().join("config.yaml"), config).unwrap();
        }
        let paths = Paths::at(state.path()).with_home(state.path());
        let env = env.with("SHELL", "/bin/sh");
        let settings = Settings::load(&paths, &env, &Overrides::default()).unwrap();
        let approver = Arc::new(ScriptedApprover::default());
        let tools = Tools::new(
            Workspace::new(workspace.path()).unwrap(),
            &paths,
            &settings,
            &env,
            approver.clone(),
        );
        Fixture {
            _workspace: workspace,
            state,
            approver,
            tools: adapt(tools),
        }
    }

    /// The workspace root as the tools name it, with links resolved.
    fn root(&self) -> PathBuf {
        self.tools.workspace.root().to_path_buf()
    }

    /// The path of `relative`, which is written with `/`, as the tools
    /// print it on this platform.
    fn path(&self, relative: &str) -> PathBuf {
        let mut path = self.root();
        path.extend(relative.split('/'));
        path
    }

    fn write(&self, relative: &str, content: &str) {
        let path = self.path(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn read(&self, relative: &str) -> String {
        fs::read_to_string(self.path(relative)).unwrap()
    }

    fn answer(&self, answers: impl IntoIterator<Item = Approval>) {
        lock(&self.approver.answers).extend(answers);
    }

    fn requests(&self) -> Vec<ApprovalRequest> {
        lock(&self.approver.requests).clone()
    }

    async fn call(&self, mode: ApprovalMode, tool: &str, arguments: Value) -> ToolOutcome {
        self.call_with(
            mode,
            tool,
            arguments,
            &Recorder::default(),
            &CancellationToken::new(),
        )
        .await
    }

    async fn call_with(
        &self,
        mode: ApprovalMode,
        tool: &str,
        arguments: Value,
        progress: &Recorder,
        cancel: &CancellationToken,
    ) -> ToolOutcome {
        let call = ToolCall::new("call_1", tool, arguments.to_string());
        self.tools.call(&call, mode, progress, cancel).await
    }

    /// The text of a call that must succeed in the default mode.
    async fn ok(&self, tool: &str, arguments: Value) -> String {
        let outcome = self.call(ApprovalMode::Default, tool, arguments).await;
        assert_eq!(outcome.status, ToolStatus::Ok, "{}", outcome.text);
        outcome.text
    }

    /// The message of a call that must fail in the default mode, without
    /// its `Error: ` prefix.
    async fn error(&self, tool: &str, arguments: Value) -> String {
        let outcome = self.call(ApprovalMode::Default, tool, arguments).await;
        assert_eq!(outcome.status, ToolStatus::Error, "{}", outcome.text);
        outcome
            .text
            .strip_prefix("Error: ")
            .unwrap_or_else(|| panic!("no Error prefix: {}", outcome.text))
            .to_owned()
    }

    fn offered(&self, mode: ApprovalMode) -> Vec<String> {
        self.tools
            .definitions(mode)
            .into_iter()
            .map(|tool| tool.name)
            .collect()
    }
}

fn shown(path: &Path) -> String {
    path.display().to_string()
}

#[tokio::test]
async fn arguments_that_are_not_a_json_object_are_an_error_the_model_can_act_on() {
    let fixture = Fixture::new();
    let cut_off = ToolCall::new("c", "write_file", r#"{"path":"a.txt","content":"par"#);
    let outcome = fixture
        .tools
        .call(
            &cut_off,
            ApprovalMode::Yolo,
            &Recorder::default(),
            &CancellationToken::new(),
        )
        .await;
    assert_eq!(outcome.status, ToolStatus::Error);
    assert!(
        outcome.text.starts_with("Error: invalid tool arguments: ")
            && outcome.text.ends_with("send it again in smaller parts."),
        "{}",
        outcome.text
    );
    assert!(!fixture.path("a.txt").exists());

    assert_eq!(
        fixture.error("read_file", json!(["a.txt"])).await,
        "invalid tool arguments: expected a JSON object"
    );
    assert_eq!(
        fixture.error("read_file", json!({})).await,
        "invalid tool arguments: missing field `path`"
    );
}

#[tokio::test]
async fn a_call_without_arguments_is_a_call_with_none() {
    let fixture = Fixture::new();
    fixture.write("a.txt", "");
    let call = ToolCall::new("c", "list_directory", "");
    let outcome = fixture
        .tools
        .call(
            &call,
            ApprovalMode::Default,
            &Recorder::default(),
            &CancellationToken::new(),
        )
        .await;
    assert_eq!(
        outcome.text,
        format!("Directory: {}\n- [file] a.txt", shown(&fixture.root()))
    );
}

#[tokio::test]
async fn a_name_that_is_no_tool_is_an_error() {
    let fixture = Fixture::new();
    assert_eq!(
        fixture.error("open_pod_bay_doors", json!({})).await,
        "unknown tool open_pod_bay_doors"
    );
}

#[tokio::test]
async fn a_call_made_after_cancellation_does_nothing() {
    let fixture = Fixture::new();
    let cancel = CancellationToken::new();
    cancel.cancel();
    let outcome = fixture
        .call_with(
            ApprovalMode::Yolo,
            "write_file",
            json!({"path": "a.txt", "content": "x"}),
            &Recorder::default(),
            &cancel,
        )
        .await;
    assert_eq!(outcome.status, ToolStatus::Cancelled);
    // Read as a failure by whoever goes by the text alone.
    assert_eq!(outcome.text, "Error: cancelled.");
    assert!(!fixture.path("a.txt").exists());
}

#[tokio::test]
async fn cancelling_while_the_user_is_asked_ends_the_call_without_the_action() {
    // Once with a prompt nobody answers, once with a yes that arrives in
    // the same moment as the cancellation.
    for unanswered in [true, false] {
        let fixture = Fixture::new();
        let cancel = CancellationToken::new();
        *lock(&fixture.approver.meanwhile) = Some(Box::new({
            let cancel = cancel.clone();
            move || cancel.cancel()
        }));
        fixture
            .approver
            .unanswered
            .store(unanswered, Ordering::Relaxed);
        fixture.answer([Approval::Yes]);
        let outcome = fixture
            .call_with(
                ApprovalMode::Default,
                "write_file",
                json!({"path": "a.txt", "content": "x"}),
                &Recorder::default(),
                &cancel,
            )
            .await;
        assert_eq!(fixture.requests().len(), 1);
        assert_eq!(outcome.status, ToolStatus::Cancelled, "{}", outcome.text);
        assert!(!fixture.path("a.txt").exists());
    }
}

#[tokio::test]
async fn an_action_nobody_is_asked_about_does_not_go_ahead_once_the_call_is_cancelled() {
    let fixture = Fixture::new();
    lock(&fixture.tools.grants).insert(AlwaysScope::Memory);
    let request = || {
        ApprovalRequest::Memory(MemoryRequest::Delete {
            key: "k".to_owned(),
        })
    };
    // In yolo the mode lets the action through, in default the user's
    // earlier "always" does.
    for mode in [ApprovalMode::Yolo, ApprovalMode::Default] {
        let (progress, cancel) = (Recorder::default(), CancellationToken::new());
        let mut call = Call {
            id: "call_1",
            mode,
            progress: &progress,
            cancel: &cancel,
            waited: Duration::ZERO,
        };
        let permitted = fixture
            .tools
            .permit(&mut call, Action::Memory, "", "", request)
            .await;
        assert!(permitted.is_ok(), "{mode:?}");

        cancel.cancel();
        let stopped = fixture
            .tools
            .permit(&mut call, Action::Memory, "", "", request)
            .await
            .unwrap_err();
        assert_eq!(stopped.status, ToolStatus::Cancelled, "{mode:?}");
    }
    assert!(fixture.requests().is_empty());
}

#[tokio::test]
async fn the_tools_offered_are_the_ones_that_can_run_in_the_mode() {
    let fixture = Fixture::new();
    let reading = ["read_file", "list_directory", "search_text", "glob"];
    let plan = fixture.offered(ApprovalMode::Plan);
    assert_eq!(plan, [&reading[..], &["run_command"]].concat());

    for mode in [
        ApprovalMode::Default,
        ApprovalMode::AutoEdit,
        ApprovalMode::Yolo,
    ] {
        let offered = fixture.offered(mode);
        let mut expected = [
            &reading[..],
            &["save_memory", "delete_memory", "run_command"],
        ]
        .concat();
        if !fixture.tools.interpreters.is_empty() {
            expected.push("execute_code");
        }
        expected.extend(["write_file", "edit_file"]);
        assert_eq!(offered, expected, "{mode:?}");
    }

    let read_only = Fixture::configured("", MapEnv::new(), Tools::read_only);
    for &mode in ApprovalMode::ALL {
        assert_eq!(
            read_only.offered(mode),
            [&reading[..], &["run_command"]].concat(),
            "{mode:?}"
        );
    }
}

#[tokio::test]
async fn tool_and_parameter_names_are_the_ones_saved_sessions_hold() {
    let fixture = Fixture::configured("", MapEnv::new(), |tools| {
        tools.with_web(Arc::new(services::FakeWeb::default()))
    });
    let definitions = fixture.tools.definitions(ApprovalMode::Default);
    let parameters = |name: &str| -> (Vec<String>, Value) {
        let tool = definitions
            .iter()
            .find(|tool| tool.name == name)
            .unwrap_or_else(|| panic!("{name} is not offered"));
        let names = tool.parameters["properties"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        (names, tool.parameters["required"].clone())
    };
    assert_eq!(
        parameters("read_file"),
        (
            vec!["limit".into(), "offset".into(), "path".into()],
            json!(["path"])
        )
    );
    assert_eq!(
        parameters("list_directory"),
        (vec!["path".into()], Value::Null)
    );
    for (tool, names, required) in [
        ("search_text", vec!["path", "pattern"], json!(["pattern"])),
        ("glob", vec!["path", "pattern"], json!(["pattern"])),
        ("web_search", vec!["query"], json!(["query"])),
        ("fetch_url", vec!["url"], json!(["url"])),
        ("save_memory", vec!["key", "value"], json!(["key", "value"])),
        ("delete_memory", vec!["key"], json!(["key"])),
        ("run_command", vec!["command"], json!(["command"])),
        (
            "write_file",
            vec!["content", "path"],
            json!(["path", "content"]),
        ),
        ("edit_file", vec!["edits", "path"], json!(["path", "edits"])),
    ] {
        let (found, found_required) = parameters(tool);
        assert_eq!(found, names, "{tool}");
        assert_eq!(found_required, required, "{tool}");
    }
    let edits = &definitions
        .iter()
        .find(|tool| tool.name == "edit_file")
        .unwrap()
        .parameters["properties"]["edits"]["items"];
    assert_eq!(edits["required"], json!(["old_text", "new_text"]));
}

#[tokio::test]
async fn the_command_tool_says_which_interpreter_runs_the_line_and_what_the_mode_does() {
    let fixture = Fixture::new();
    let description = |mode| {
        fixture
            .tools
            .definitions(mode)
            .into_iter()
            .find(|tool| tool.name == "run_command")
            .unwrap()
            .description
    };
    let interpreter = fixture.tools.interpreter().name().to_owned();
    for &mode in ApprovalMode::ALL {
        assert!(
            description(mode).starts_with(&format!("Run a command line with {interpreter} ")),
            "{}",
            description(mode)
        );
        assert!(description(mode).contains("stopped after 120 seconds"));
    }
    assert!(description(ApprovalMode::Plan).contains("Only commands that inspect state"));
    assert!(description(ApprovalMode::Default).contains("require user approval"));
    assert!(description(ApprovalMode::Yolo).contains("without asking the user"));
}
