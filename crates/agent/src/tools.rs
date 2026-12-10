//! The tools a model may call, and what stands between a call and its
//! effect.
//!
//! Every call takes the same road: the arguments are read, the approval
//! matrix says whether the action runs, is asked about or is refused, and
//! only then does anything happen. Commands are classified by the local
//! policy first and run through its runner; file access is confined to the
//! workspace; nothing a tool reads is ever obeyed.

mod code;
mod command;
mod files;
mod glob;
mod mcp;
mod memory;
mod schema;
mod search;
#[cfg(test)]
mod tests;
mod web;
mod write;

use std::collections::HashSet;
use std::fmt::Display;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use gpterminal_ai::{ToolCall, ToolDef};
use gpterminal_core::env::Env;
use gpterminal_core::fsutil;
use gpterminal_core::memory::MemoryStore;
use gpterminal_core::paths::Paths;
use gpterminal_core::settings::{ApprovalMode, Settings};
use gpterminal_core::system::Clock;
use gpterminal_exec::{
    Consent, Dialect, HookContext, HookEvent, Hooks, Interpreter, MAX_OUTPUT_CHARS, Policy, Runner,
    Workspace, WorkspaceError,
};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::approval::{Action, AlwaysScope, Approval, ApprovalRequest, Approver, Gate, gate};
use crate::ports::{McpTools, Web};
use crate::snapshot::{Snapshots, Undo};
use crate::toolbox::{ToolOutcome, ToolProgress, ToolStatus, Toolbox};

/// The built-in tools and the MCP tools of one session.
pub struct Tools {
    workspace: Workspace,
    dirs: Mutex<Dirs>,
    home: Option<PathBuf>,
    /// Reads command lines in the grammar of the interpreter that runs them.
    policy: Policy,
    /// Reads the shell scripts `execute_code` is given, which bash runs
    /// whatever the interpreter for command lines is.
    script_policy: Policy,
    runner: Runner,
    command_timeout: Option<Duration>,
    hooks: Hooks,
    hook_interpreter: Interpreter,
    approver: Arc<dyn Approver>,
    writable: bool,
    memory: MemoryStore,
    web: Option<Arc<dyn Web>>,
    mcp: Option<Arc<dyn McpTools>>,
    interpreters: code::Interpreters,
    grants: Mutex<HashSet<AlwaysScope>>,
    snapshots: Arc<Mutex<Snapshots>>,
}

/// Where commands run and relative paths start. A command line that is
/// nothing but a `cd` moves it, as it would in a terminal.
struct Dirs {
    current: PathBuf,
    previous: Option<PathBuf>,
}

impl Tools {
    /// The tools of a session that works in `workspace`. Commands run under
    /// the interpreter chosen for model-issued lines, with the time limit,
    /// the hooks and the policy switch of `settings`; every question to the
    /// user goes to `approver`.
    pub fn new(
        workspace: Workspace,
        paths: &Paths,
        settings: &Settings,
        env: &dyn Env,
        approver: Arc<dyn Approver>,
    ) -> Tools {
        let shell = env.get("SHELL");
        let interpreter = Interpreter::for_model(shell.as_deref());
        let hook_interpreter = Interpreter::for_user(shell.as_deref());
        let hooks = settings.hooks().clone();
        let relaxed = settings.exec_policy_relaxed();
        Tools {
            dirs: Mutex::new(Dirs {
                current: workspace.root().to_path_buf(),
                previous: None,
            }),
            workspace,
            home: paths.home_dir().map(Path::to_path_buf),
            policy: Policy::new(interpreter.dialect()).relaxed(relaxed),
            script_policy: Policy::new(Dialect::Posix).relaxed(relaxed),
            runner: Runner::new(interpreter)
                .timeout(settings.command_timeout())
                .hooks(hooks.clone(), hook_interpreter.clone()),
            command_timeout: settings.command_timeout(),
            hooks,
            hook_interpreter,
            approver,
            writable: true,
            memory: MemoryStore::new(paths, Clock::system()),
            web: None,
            mcp: None,
            interpreters: code::Interpreters::detect(),
            grants: Mutex::new(HashSet::new()),
            snapshots: Arc::new(Mutex::new(Snapshots::new())),
        }
    }

    /// For a session that must not change anything: no file writes, no code
    /// execution, no memory changes, only commands the policy proves to be
    /// inspection and only MCP tools their server marks read-only.
    pub fn read_only(mut self) -> Tools {
        self.writable = false;
        self
    }

    /// Adds `web_search` and `fetch_url`.
    pub fn with_web(mut self, web: Arc<dyn Web>) -> Tools {
        self.web = Some(web);
        self
    }

    /// Adds the tools of the connected MCP servers.
    pub fn with_mcp(mut self, mcp: Arc<dyn McpTools>) -> Tools {
        self.mcp = Some(mcp);
        self
    }

    /// The interpreter that runs `run_command` lines; prompts name it.
    pub fn interpreter(&self) -> &Interpreter {
        self.runner.interpreter()
    }

    fn cwd(&self) -> PathBuf {
        lock(&self.dirs).current.clone()
    }

    /// The place a path given by the model leads to, when that is inside
    /// the workspace. Models pad paths with spaces and line ends, so the
    /// path is taken without them, unless what it names with them exists:
    /// a file called ` notes.txt` can be listed and must be readable too.
    fn resolve(&self, path: &str) -> Result<PathBuf, Reply> {
        let cwd = self.cwd();
        let trimmed = path.trim();
        if trimmed != path
            && let Ok(as_written) = self.workspace.resolve(&cwd, path)
            && as_written.symlink_metadata().is_ok()
        {
            return Ok(as_written);
        }
        self.confined(&cwd, Path::new(trimmed))
    }

    /// Where `target` leads from `from`, when that is inside the workspace.
    fn confined(&self, from: &Path, target: &Path) -> Result<PathBuf, Reply> {
        self.workspace
            .resolve(from, target)
            .map_err(|error| match error {
                WorkspaceError::Escape { .. } => Reply::error(format!(
                    "path {:?} is outside the workspace {}",
                    target.display().to_string(),
                    self.workspace.root().display()
                )),
                other => Reply::error(other),
            })
    }

    /// Settles whether an action goes ahead: at once, after the user said
    /// yes, or not at all. `plan_notice` is what the model reads when the
    /// mode refuses, `rejection` when the user does.
    async fn permit(
        &self,
        call: &mut Call<'_>,
        action: Action,
        plan_notice: &str,
        rejection: &str,
        request: impl FnOnce() -> ApprovalRequest + Send,
    ) -> Result<Consent, Reply> {
        match gate(call.mode, action) {
            Gate::Run => call.unasked(),
            Gate::Refuse => Err(Reply::denied(plan_notice)),
            Gate::Ask => {
                let request = request();
                let scope = request.always();
                if scope
                    .as_ref()
                    .is_some_and(|scope| lock(&self.grants).contains(scope))
                {
                    return call.unasked();
                }
                let asked = Instant::now();
                let answer = tokio::select! {
                    biased;
                    () = call.cancel.cancelled() => None,
                    answer = self.approver.approve(&request, call.cancel) => Some(answer),
                };
                call.waited += asked.elapsed();
                // A yes that arrives together with the cancellation is not
                // acted on: cancelling a turn takes down its prompts.
                let answer = answer.filter(|_| !call.cancel.is_cancelled());
                match answer {
                    None => Err(Reply::cancelled()),
                    Some(Approval::No) => Err(Reply::denied(rejection)),
                    Some(Approval::Yes) => Ok(Consent::User),
                    Some(Approval::Always) => {
                        if let Some(scope) = scope {
                            lock(&self.grants).insert(scope);
                        }
                        Ok(Consent::User)
                    }
                }
            }
        }
    }

    async fn dispatch(&self, tool: &ToolCall, call: &mut Call<'_>) -> Reply {
        let arguments = match tool.parsed_arguments() {
            Ok(arguments @ Value::Object(_)) => arguments,
            Ok(_) => return Reply::error("invalid tool arguments: expected a JSON object"),
            Err(error) => {
                return Reply::error(format!(
                    "invalid tool arguments: {error}. If the call was cut off by the output \
                     limit, send it again in smaller parts."
                ));
            }
        };
        let flow = match tool.name.as_str() {
            "read_file" => self.read_file(arguments, call).await,
            "list_directory" => self.list_directory(arguments, call).await,
            "search_text" => self.search_text(arguments, call).await,
            "glob" => self.glob(arguments, call).await,
            "web_search" => self.web_search(arguments, call).await,
            "fetch_url" => self.fetch_url(arguments, call).await,
            "save_memory" => self.save_memory(arguments, call).await,
            "delete_memory" => self.delete_memory(arguments, call).await,
            "run_command" => self.run_command(arguments, call).await,
            "execute_code" => self.execute_code(arguments, call).await,
            "write_file" => self.write_file(arguments, call).await,
            "edit_file" => self.edit_file(arguments, call).await,
            name => self.call_mcp(name, arguments, call).await,
        };
        flow.unwrap_or_else(|reply| reply)
    }

    /// Runs the user's `pre_tool` or `post_tool` hooks. A hook cannot stop
    /// the call; one that fails is reported as a notice.
    async fn fire(&self, event: HookEvent, context: &HookContext<'_>, call: &Call<'_>) {
        self.hooks
            .fire(
                event,
                context,
                &self.hook_interpreter,
                call.cancel,
                |report| {
                    if let Some(failure) = report.failure() {
                        call.progress.notice(call.id, &failure);
                    }
                },
            )
            .await;
    }

    /// The refusal of a tool that changes something, in a session that must
    /// not.
    fn require_writable(&self, tool: &str) -> Result<(), Reply> {
        if self.writable {
            Ok(())
        } else {
            Err(Reply::denied(format!(
                "Error: {tool} is not available in read-only chat mode"
            )))
        }
    }
}

#[async_trait]
impl Toolbox for Tools {
    fn definitions(&self, mode: ApprovalMode) -> Vec<ToolDef> {
        schema::definitions(self, mode)
    }

    async fn call(
        &self,
        tool: &ToolCall,
        mode: ApprovalMode,
        progress: &dyn ToolProgress,
        cancel: &CancellationToken,
    ) -> ToolOutcome {
        let mut call = Call {
            id: &tool.id,
            mode,
            progress,
            cancel,
            waited: Duration::ZERO,
        };
        if cancel.is_cancelled() {
            return Reply::cancelled().into_outcome(Duration::ZERO);
        }
        let cwd = self.cwd();
        let context = HookContext {
            work_dir: Some(&cwd),
            tool: Some(&tool.name),
            ..HookContext::default()
        };
        self.fire(HookEvent::PreTool, &context, &call).await;
        // A hook may take up to half a minute. A turn cancelled meanwhile
        // must not go on to write a file or call a server.
        if cancel.is_cancelled() {
            return Reply::cancelled().into_outcome(Duration::ZERO);
        }

        let started = Instant::now();
        let reply = self.dispatch(tool, &mut call).await;
        let duration = started.elapsed().saturating_sub(call.waited);

        let context = HookContext {
            exit_code: Some(
                reply
                    .exit_code
                    .unwrap_or(i32::from(reply.status != ToolStatus::Ok)),
            ),
            duration: Some(duration),
            output: Some(&reply.text),
            ..context
        };
        self.fire(HookEvent::PostTool, &context, &call).await;
        reply.into_outcome(duration)
    }

    fn begin_turn(&self) {
        lock(&self.snapshots).begin_turn();
    }

    fn undo_last_turn(&self) -> io::Result<Undo> {
        lock(&self.snapshots).undo_last_turn()
    }
}

/// One call on its way through a tool.
struct Call<'a> {
    id: &'a str,
    mode: ApprovalMode,
    progress: &'a dyn ToolProgress,
    cancel: &'a CancellationToken,
    /// Time spent waiting for the user's answer, which is not the tool's.
    waited: Duration,
}

impl Call<'_> {
    /// The go-ahead for an action nobody is asked about. It is the last
    /// look at the token before the action: the tool may have read files
    /// since the call began, and that takes time.
    fn unasked(&self) -> Result<Consent, Reply> {
        if self.cancel.is_cancelled() {
            Err(Reply::cancelled())
        } else {
            Ok(Consent::Flag)
        }
    }

    /// Waits for `work`, which another module does, no longer than the call
    /// lasts. That module is handed the token too, but whether a turn can be
    /// interrupted must not depend on every server and every peer behind it
    /// answering.
    async fn unless_cancelled<T>(&self, work: impl Future<Output = T> + Send) -> Result<T, Reply> {
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => Err(Reply::cancelled()),
            done = work => Ok(done),
        }
    }
}

/// What a tool answers, before it is timed.
#[derive(Debug)]
struct Reply {
    status: ToolStatus,
    text: String,
    exit_code: Option<i32>,
}

/// A tool's way out: `Err` carries the reply of a call that ended early.
type Flow = Result<Reply, Reply>;

impl Reply {
    fn ok(text: impl Into<String>) -> Reply {
        Reply {
            status: ToolStatus::Ok,
            text: text.into(),
            exit_code: None,
        }
    }

    /// A failure. The `Error: ` prefix is what 3.x clients test for.
    fn error(message: impl Display) -> Reply {
        Reply {
            status: ToolStatus::Error,
            text: format!("Error: {message}"),
            exit_code: None,
        }
    }

    fn denied(text: impl Into<String>) -> Reply {
        Reply {
            status: ToolStatus::Denied,
            text: text.into(),
            exit_code: None,
        }
    }

    /// Worded as a failure: a 3.x client of serve tells an error from a
    /// result by its `Error:` start, and so does the runner's own text for
    /// a call the response ended before.
    fn cancelled() -> Reply {
        Reply {
            status: ToolStatus::Cancelled,
            text: "Error: cancelled.".to_owned(),
            exit_code: None,
        }
    }

    fn with_exit_code(mut self, code: i32) -> Reply {
        self.exit_code = Some(code);
        self
    }

    fn into_outcome(self, duration: Duration) -> ToolOutcome {
        ToolOutcome {
            status: self.status,
            text: self.text,
            duration,
            exit_code: self.exit_code,
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // The state behind these locks is replaced whole, never left half
    // updated, so it is still good after a panic elsewhere.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn parse<T: DeserializeOwned>(arguments: Value) -> Result<T, Reply> {
    serde_json::from_value(arguments)
        .map_err(|error| Reply::error(format!("invalid tool arguments: {error}")))
}

/// Runs file-system work off the async threads.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Reply> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| Reply::error("the tool stopped unexpectedly"))
}

/// A result cut to what a model is sent at most, on a character boundary.
fn capped(text: String) -> String {
    let kept = fsutil::head(&text, MAX_OUTPUT_CHARS);
    if kept.len() == text.len() {
        text
    } else {
        format!("{kept}\n...[truncated]")
    }
}

/// A path as search results show it: from the working directory with `/`
/// between the names, so that it can be handed straight back to a tool;
/// absolute when it does not lie under the working directory.
fn shown_from(cwd: &Path, path: &Path) -> String {
    match path.strip_prefix(cwd) {
        Ok(relative) if !relative.as_os_str().is_empty() => {
            let names: Vec<_> = relative.iter().map(|name| name.to_string_lossy()).collect();
            names.join("/")
        }
        _ => path.display().to_string(),
    }
}
