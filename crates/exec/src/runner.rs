//! Runs command lines that have been authorised.
//!
//! The runner does not take a string. It takes an [`Authorized`], which
//! exists only for a line the policy allowed (or the user confirmed), or
//! for a line the user wrote themselves. What it guarantees for a captured
//! run: the configured hooks fire around the command; output is one stream
//! in the order the command wrote it, forwarded live and kept as head and
//! tail around a marker past 60,000 characters; a time limit or a
//! cancellation stops the whole process tree; a command that could not
//! start is an error, never an exit status.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use crate::decision::{Authorized, Dialect};
use crate::hooks::{HookContext, HookEvent, HookReport, Hooks};
use crate::policy::{self, CdTarget};
use crate::process::{Exit, ProcessError, Program, Stdin, find_program};

/// The time limit for a captured command unless [`Runner::timeout`] says
/// otherwise.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

/// How many characters of a command's output are kept.
pub const MAX_OUTPUT_CHARS: usize = 60_000;

/// POSIX shells whose grammar the policy reads.
const POLICY_SHELLS: [&str; 5] = ["bash", "zsh", "sh", "dash", "ksh"];

/// What an interpreter prints in front of the directory it is in after a
/// `cd` that only it could resolve.
const CD_MARKER: &str = "__GPTERMINAL_CWD__:";

/// How much of the output of such a `cd` is kept, in bytes: an error
/// message and one path.
const CD_OUTPUT_LIMIT: usize = 64 * 1024;

/// The program that interprets a command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interpreter {
    program: PathBuf,
    name: String,
    dialect: Dialect,
}

impl Interpreter {
    /// The interpreter for commands a model issues. On Unix that is `shell`
    /// (the value of `$SHELL`) when it is bash, zsh, sh, dash or ksh,
    /// otherwise bash, otherwise sh: never a shell whose grammar the policy
    /// cannot read. On Windows it is pwsh, else Windows PowerShell, else
    /// cmd.
    pub fn for_model(shell: Option<&str>) -> Self {
        Self::select_for_model(cfg!(windows), shell, &|name| find_program(name))
    }

    /// The interpreter for hooks, which the user wrote for their own shell:
    /// `$SHELL` whatever it is, otherwise bash, otherwise sh; `cmd` on
    /// Windows, as in 3.3.
    pub fn for_user(shell: Option<&str>) -> Self {
        Self::select_for_user(cfg!(windows), shell, &|name| find_program(name))
    }

    fn select_for_model(
        windows: bool,
        shell: Option<&str>,
        find: &dyn Fn(&str) -> Option<PathBuf>,
    ) -> Self {
        if windows {
            return ["pwsh", "powershell"]
                .into_iter()
                .find_map(find)
                .map_or_else(|| Interpreter::named("cmd"), Interpreter::at);
        }
        shell
            .filter(|shell| POLICY_SHELLS.contains(&program_stem(Path::new(shell)).as_str()))
            .and_then(find)
            .or_else(|| find("bash"))
            .map_or_else(|| Interpreter::named("sh"), Interpreter::at)
    }

    fn select_for_user(
        windows: bool,
        shell: Option<&str>,
        find: &dyn Fn(&str) -> Option<PathBuf>,
    ) -> Self {
        if windows {
            return Interpreter::named("cmd");
        }
        shell
            .filter(|shell| !shell.is_empty())
            .and_then(find)
            .or_else(|| find("bash"))
            .map_or_else(|| Interpreter::named("sh"), Interpreter::at)
    }

    fn at(program: PathBuf) -> Self {
        let name = program_stem(&program);
        let dialect = Dialect::of_shell(&name);
        Interpreter {
            program,
            name,
            dialect,
        }
    }

    /// An interpreter left for the operating system to find on `PATH`.
    fn named(name: &str) -> Self {
        Interpreter::at(PathBuf::from(name))
    }

    /// `bash`, `zsh`, `pwsh`, `cmd`: what to tell a model its command will
    /// be run by.
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn program(&self) -> &Path {
        &self.program
    }

    /// The grammar this interpreter reads, and so the [`policy::Policy`]
    /// that must classify what it is to run.
    pub fn dialect(&self) -> Dialect {
        self.dialect
    }

    /// The process that runs `command`. `attended` says a person is at the
    /// terminal the process inherits.
    pub(crate) fn invoke(&self, command: &Authorized, attended: bool) -> Program {
        self.run_line(command.command(), attended)
    }

    fn run_line(&self, line: &str, attended: bool) -> Program {
        let program = Program::new(&self.program);
        match self.dialect {
            Dialect::Posix => program.arg("-c").arg(line),
            Dialect::PowerShell => {
                let program = program.args(["-NoLogo", "-NoProfile"]);
                let program = if attended {
                    program
                } else {
                    // Nobody can answer a prompt: fail instead of waiting.
                    program.arg("-NonInteractive")
                };
                program.args(["-Command", line])
            }
            Dialect::Cmd => cmd_line(program, line),
        }
    }

    /// The text that runs a `cd` line and then has the interpreter say
    /// where it is, after [`CD_MARKER`]. Nothing is said when the `cd`
    /// failed. `previous` is what `$OLDPWD` and `~-` are to mean.
    fn reporting_directory(&self, cd_line: &str, previous: Option<&Path>) -> String {
        match self.dialect {
            Dialect::Posix => {
                // Going there and back makes the caller's previous
                // directory the shell's own: bash before 4.4 drops an
                // inherited `OLDPWD`, and zsh does not read an assigned
                // one for `~-`.
                let before = previous
                    .and_then(Path::to_str)
                    .map(|dir| {
                        let quoted = dir.replace('\'', "'\\''");
                        format!("cd '{quoted}' >/dev/null 2>&1 && cd - >/dev/null 2>&1\n")
                    })
                    .unwrap_or_default();
                // On lines of their own: a comment that ends the `cd` line
                // must not take the rest with it.
                format!(
                    "{before}{cd_line}\n[ $? -eq 0 ] || exit 1\nprintf '\\n%s%s\\n' '{CD_MARKER}' \"$PWD\""
                )
            }
            Dialect::PowerShell => format!(
                "{cd_line}\nif (-not $?) {{ exit 1 }}\n'{CD_MARKER}' + (Get-Location).ProviderPath"
            ),
            // cmd runs one line, and expands `%CD%` before the `cd` has
            // run; `cd` with nothing after it prints the directory.
            Dialect::Cmd => format!("{cd_line} && echo {CD_MARKER}&& cd"),
        }
    }
}

/// `cmd /S /C "line"`: with `/S`, cmd drops the first and the last quote
/// and runs what is between them as typed, so quotes inside the line
/// survive.
#[cfg(windows)]
fn cmd_line(program: Program, line: &str) -> Program {
    program.args(["/S", "/C"]).raw_arg(format!("\"{line}\""))
}

/// cmd does not exist off Windows; the line is passed as one argument so
/// that the failure to start names the right program.
#[cfg(not(windows))]
fn cmd_line(program: Program, line: &str) -> Program {
    program.args(["/S", "/C", line])
}

/// The file name of a program in lower case, without `.exe`.
fn program_stem(program: &Path) -> String {
    let name = program
        .file_name()
        .map(|name| name.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    match name.strip_suffix(".exe") {
        Some(stem) => stem.to_owned(),
        None => name,
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RunError {
    /// The line was classified under one grammar and would be run by an
    /// interpreter that reads another, to which it may mean something else.
    #[error("the command was classified as a {classified} line but would be run by {interpreter}")]
    DialectMismatch {
        classified: Dialect,
        interpreter: String,
    },
    /// A captured run was cancelled. What the command had printed by then
    /// is kept, capped like any output.
    #[error("the command was cancelled")]
    Cancelled { output: String, truncated: bool },
    #[error(transparent)]
    Process(#[from] ProcessError),
}

impl RunError {
    pub fn is_cancelled(&self) -> bool {
        matches!(
            self,
            RunError::Cancelled { .. } | RunError::Process(ProcessError::Cancelled { .. })
        )
    }
}

/// What happens while a command runs.
#[derive(Debug)]
pub enum RunEvent<'a> {
    /// Output as it arrives, before any capping: stdout and stderr as the
    /// one stream the command wrote them as.
    Output(&'a [u8]),
    /// A hook has finished, well or badly.
    Hook(&'a HookReport),
}

type EventSink = Arc<Mutex<Box<dyn FnMut(RunEvent<'_>) + Send>>>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A sink or transcript that panicked mid-update is still the best
    // record there is of what the command printed.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn emit(sink: &Option<EventSink>, event: RunEvent<'_>) {
    if let Some(sink) = sink {
        let mut sink = lock(sink);
        (*sink)(event);
    }
}

/// The result of a captured run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOutput {
    /// stdout and stderr as one text, in the order they were written. Past
    /// [`MAX_OUTPUT_CHARS`] the first and the last half are kept around a
    /// line that says how much is missing.
    pub output: String,
    pub truncated: bool,
    pub exit: Exit,
    pub duration: Duration,
}

impl RunOutput {
    pub fn success(&self) -> bool {
        self.exit.success()
    }
}

/// Runs authorised command lines with one interpreter.
#[derive(Debug, Clone)]
pub struct Runner {
    interpreter: Interpreter,
    hooks: Hooks,
    hook_interpreter: Interpreter,
    timeout: Option<Duration>,
}

impl Runner {
    pub fn new(interpreter: Interpreter) -> Self {
        Runner {
            hook_interpreter: interpreter.clone(),
            interpreter,
            hooks: Hooks::default(),
            timeout: Some(DEFAULT_TIMEOUT),
        }
    }

    /// The time limit for captured commands; `None` for no limit. A command
    /// run with [`Run::interactive`] is not limited: the user watches it
    /// and can stop it.
    pub fn timeout(mut self, limit: Option<Duration>) -> Self {
        self.timeout = limit;
        self
    }

    /// The `pre_command` and `post_command` hooks to fire around every
    /// command, and the interpreter that runs them.
    pub fn hooks(mut self, hooks: Hooks, interpreter: Interpreter) -> Self {
        self.hooks = hooks;
        self.hook_interpreter = interpreter;
        self
    }

    pub fn interpreter(&self) -> &Interpreter {
        &self.interpreter
    }

    /// Prepares a run of `command`.
    pub fn command<'a>(&'a self, command: &'a Authorized) -> Run<'a> {
        Run {
            runner: self,
            command,
            current_dir: None,
            env: Vec::new(),
            stdin: None,
            cancel: CancellationToken::new(),
            events: None,
        }
    }
}

/// One run of a command, being set up.
pub struct Run<'a> {
    runner: &'a Runner,
    command: &'a Authorized,
    current_dir: Option<PathBuf>,
    env: Vec<(OsString, OsString)>,
    stdin: Option<Stdin>,
    cancel: CancellationToken,
    events: Option<EventSink>,
}

impl Run<'_> {
    /// The working directory of the command and of its hooks.
    pub fn current_dir(mut self, dir: impl AsRef<Path>) -> Self {
        self.current_dir = Some(dir.as_ref().to_path_buf());
        self
    }

    /// Adds or replaces one variable of the inherited environment.
    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    /// Defaults to no input for a captured run and to this process's
    /// standard input for an interactive one.
    pub fn stdin(mut self, stdin: Stdin) -> Self {
        self.stdin = Some(stdin);
        self
    }

    /// Stops the command, its whole process tree and any hook when the
    /// token is cancelled; the run then ends in an error for which
    /// [`RunError::is_cancelled`] holds, and no further hook fires.
    pub fn cancel(mut self, token: CancellationToken) -> Self {
        self.cancel = token;
        self
    }

    /// Receives output as it arrives and a report for every hook. The sink
    /// runs on the task that drives the process, so it must not block.
    pub fn on_event(mut self, sink: impl FnMut(RunEvent<'_>) + Send + 'static) -> Self {
        self.events = Some(Arc::new(Mutex::new(Box::new(sink))));
        self
    }

    /// Runs the command to its end with its output captured. A cancelled
    /// run ends in [`RunError::Cancelled`], which carries what the command
    /// printed until then.
    pub async fn output(&self) -> Result<RunOutput, RunError> {
        self.check_dialect()?;
        self.fire(HookEvent::PreCommand, &self.hook_context()).await;

        let transcript = Arc::new(Mutex::new(Transcript::default()));
        let sink = {
            let transcript = Arc::clone(&transcript);
            let events = self.events.clone();
            move |_, bytes: &[u8]| {
                lock(&transcript).push(bytes);
                emit(&events, RunEvent::Output(bytes));
            }
        };
        let mut program = self
            .program(false)
            .stdin(self.stdin.clone().unwrap_or(Stdin::Null))
            .merge_stderr()
            // The transcript above is the capture; the process keeps none.
            .max_output(0)
            .on_output(sink);
        if let Some(limit) = self.runner.timeout {
            program = program.timeout(limit);
        }

        let started = Instant::now();
        let finished = program.output().await;
        let duration = started.elapsed();
        let (output, truncated) = std::mem::take(&mut *lock(&transcript)).finish();
        let finished = match finished {
            Ok(finished) => finished,
            Err(ProcessError::Cancelled { .. }) => {
                return Err(RunError::Cancelled { output, truncated });
            }
            Err(error) => return Err(error.into()),
        };
        let result = RunOutput {
            output,
            truncated,
            exit: finished.exit(),
            duration,
        };

        let context = HookContext {
            exit_code: Some(result.exit.shell_code()),
            duration: Some(duration),
            output: Some(&result.output),
            ..self.hook_context()
        };
        self.fire(HookEvent::PostCommand, &context).await;
        Ok(result)
    }

    /// Runs the command to its end on this process's terminal: it inherits
    /// standard output and error, and standard input unless
    /// [`stdin`](Self::stdin) says otherwise. There is no time limit.
    pub async fn interactive(&self) -> Result<Exit, RunError> {
        self.check_dialect()?;
        self.fire(HookEvent::PreCommand, &self.hook_context()).await;

        let mut program = self.program(true);
        if let Some(stdin) = self.stdin.clone() {
            program = program.stdin(stdin);
        }
        let started = Instant::now();
        let exit = program.status().await?;

        let context = HookContext {
            exit_code: Some(exit.shell_code()),
            duration: Some(started.elapsed()),
            ..self.hook_context()
        };
        self.fire(HookEvent::PostCommand, &context).await;
        Ok(exit)
    }

    /// Applies the command to the working directory a caller keeps between
    /// commands, when the command is nothing but a `cd`.
    ///
    /// `Ok(None)` says the line is something else (`cd x && make`,
    /// `cd "$(git rev-parse --show-toplevel)"`, any other command): run it
    /// with [`output`](Self::output), which leaves the kept directory as
    /// it is. Otherwise the hooks fire as for any command and the answer
    /// is the new directory, checked to exist, or why there is none.
    ///
    /// A target written out in a POSIX line is resolved here, without a
    /// process: the path is the logical one, as `$PWD` would show it, with
    /// `..` applied to the text and links left alone. A target that needs
    /// expanding (`$VAR`, `~user`, a pattern), and every PowerShell or cmd
    /// line, is run by the interpreter, which then reports where it is.
    /// `home` and `previous` are where `cd` and `cd -` lead.
    ///
    /// 3.3 ran a POSIX script through `$SHELL` for every `cd`, which
    /// failed under fish and did nothing under cmd.
    pub async fn change_directory(
        &self,
        home: Option<&Path>,
        previous: Option<&Path>,
    ) -> Result<Option<Result<PathBuf, CdError>>, RunError> {
        self.check_dialect()?;
        let dialect = self.runner.interpreter.dialect();
        let Some(target) = policy::plain_cd(self.command.command(), dialect) else {
            return Ok(None);
        };
        self.fire(HookEvent::PreCommand, &self.hook_context()).await;

        let started = Instant::now();
        let at_home = |path: &str| home.map(|home| home.join(path)).ok_or(CdError::NoHome);
        let moved = match target {
            CdTarget::Interpreter => self.directory_after_cd(previous).await?,
            CdTarget::Home => at_home("").and_then(existing_directory),
            CdTarget::Previous => previous
                .map(Path::to_path_buf)
                .ok_or(CdError::NoPrevious)
                .and_then(existing_directory),
            CdTarget::Path {
                from_home: true,
                path,
            } => at_home(&path).and_then(existing_directory),
            CdTarget::Path {
                from_home: false,
                path,
            } => {
                let from_here = match &self.current_dir {
                    Some(dir) => Ok(dir.join(&path)),
                    None => std::path::absolute(&path),
                };
                from_here
                    .map_err(|source| CdError::Inaccessible {
                        dir: PathBuf::from(&path),
                        source,
                    })
                    .and_then(existing_directory)
            }
        };

        let context = HookContext {
            exit_code: Some(i32::from(moved.is_err())),
            duration: Some(started.elapsed()),
            ..self.hook_context()
        };
        self.fire(HookEvent::PostCommand, &context).await;
        Ok(Some(moved))
    }

    /// Has the interpreter run the `cd` line and say where that left it.
    async fn directory_after_cd(
        &self,
        previous: Option<&Path>,
    ) -> Result<Result<PathBuf, CdError>, RunError> {
        let interpreter = &self.runner.interpreter;
        let script = interpreter.reporting_directory(self.command.command(), previous);
        let mut program = interpreter.run_line(&script, false);
        if let (Dialect::Posix, Some(dir)) = (interpreter.dialect(), &self.current_dir) {
            // A shell keeps an inherited `PWD` that names the directory it
            // starts in: the logical path the caller kept stays the one
            // `$PWD` shows.
            program = program.env("PWD", dir);
        }
        let mut program = program
            .envs(self.env.iter().map(|(key, value)| (key, value)))
            .cancel(self.cancel.clone())
            .stdin(Stdin::Null)
            .merge_stderr()
            .max_output(CD_OUTPUT_LIMIT);
        if let Some(dir) = &self.current_dir {
            program = program.current_dir(dir);
        }
        if let Some(limit) = self.runner.timeout {
            program = program.timeout(limit);
        }
        let finished = program.output().await?;

        let text = finished.stdout_text();
        let (said, reported) = match text.rsplit_once(CD_MARKER) {
            Some((before, after)) => (before, after.trim_start().lines().next()),
            None => (text.as_str(), None),
        };
        Ok(match reported.filter(|_| finished.success()) {
            Some(dir) => existing_directory(PathBuf::from(dir)),
            None if said.trim().is_empty() => Err(CdError::Refused(format!(
                "cd: {} ended with status {}",
                interpreter.name(),
                finished.exit().shell_code()
            ))),
            None => Err(CdError::Refused(said.trim().to_owned())),
        })
    }

    fn check_dialect(&self) -> Result<(), RunError> {
        let interpreter = &self.runner.interpreter;
        match self.command.classified_as() {
            Some(classified) if classified != interpreter.dialect() => {
                Err(RunError::DialectMismatch {
                    classified,
                    interpreter: interpreter.name().to_owned(),
                })
            }
            _ => Ok(()),
        }
    }

    fn program(&self, attended: bool) -> Program {
        let mut program = self
            .runner
            .interpreter
            .invoke(self.command, attended)
            .envs(self.env.iter().map(|(key, value)| (key, value)))
            .cancel(self.cancel.clone());
        if let Some(dir) = &self.current_dir {
            program = program.current_dir(dir);
        }
        program
    }

    fn hook_context(&self) -> HookContext<'_> {
        HookContext {
            work_dir: self.current_dir.as_deref(),
            command: Some(self.command.command()),
            ..HookContext::default()
        }
    }

    async fn fire(&self, event: HookEvent, context: &HookContext<'_>) {
        self.runner
            .hooks
            .fire(
                event,
                context,
                &self.runner.hook_interpreter,
                &self.cancel,
                |report| emit(&self.events, RunEvent::Hook(report)),
            )
            .await;
    }
}

/// What is kept of a command's output: the first and the last half of
/// [`MAX_OUTPUT_CHARS`], counted in characters so that the cut never lands
/// inside one.
#[derive(Debug, Default)]
struct Transcript {
    head: String,
    head_chars: usize,
    tail: VecDeque<char>,
    total_chars: usize,
    /// The start of a character whose remaining bytes have not arrived.
    partial: Vec<u8>,
}

impl Transcript {
    const HALF: usize = MAX_OUTPUT_CHARS / 2;

    fn push(&mut self, bytes: &[u8]) {
        let mut pending = std::mem::take(&mut self.partial);
        pending.extend_from_slice(bytes);
        let mut rest = pending.as_slice();
        loop {
            match std::str::from_utf8(rest) {
                Ok(text) => {
                    self.push_text(text);
                    break;
                }
                Err(error) => {
                    let (valid, after) = rest.split_at(error.valid_up_to());
                    self.push_text(&String::from_utf8_lossy(valid));
                    match error.error_len() {
                        Some(invalid) => {
                            self.push_text("\u{fffd}");
                            rest = &after[invalid..];
                        }
                        None => {
                            self.partial = after.to_vec();
                            break;
                        }
                    }
                }
            }
        }
    }

    fn push_text(&mut self, text: &str) {
        for c in text.chars() {
            self.total_chars += 1;
            if self.head_chars < Self::HALF {
                self.head.push(c);
                self.head_chars += 1;
            } else {
                if self.tail.len() == Self::HALF {
                    self.tail.pop_front();
                }
                self.tail.push_back(c);
            }
        }
    }

    /// The text and whether anything was left out of it.
    fn finish(mut self) -> (String, bool) {
        if !self.partial.is_empty() {
            self.partial.clear();
            self.push_text("\u{fffd}");
        }
        let omitted = self.total_chars - self.head_chars - self.tail.len();
        let mut text = self.head;
        if omitted > 0 {
            text.push_str(&format!("\n[... {omitted} characters omitted ...]\n"));
        }
        text.extend(self.tail);
        (text, omitted > 0)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CdError {
    #[error("cd: HOME is not set")]
    NoHome,
    #[error("cd: no previous directory")]
    NoPrevious,
    #[error("cd: {}: {source}", dir.display())]
    Inaccessible {
        dir: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("cd: not a directory: {}", .0.display())]
    NotADirectory(PathBuf),
    /// The interpreter could not change directory; the text is what it
    /// said.
    #[error("{0}")]
    Refused(String),
}

/// The directory in its logical form, when it is one the user can enter.
fn existing_directory(dir: PathBuf) -> Result<PathBuf, CdError> {
    let dir = logical(&dir);
    match std::fs::metadata(&dir) {
        Ok(found) if found.is_dir() => {}
        Ok(_) => return Err(CdError::NotADirectory(dir)),
        Err(source) => return Err(CdError::Inaccessible { dir, source }),
    }
    // A directory without search permission cannot be entered, and a shell
    // refuses to `cd` there. Looking up `.` inside it needs that
    // permission, and nothing else does.
    match std::fs::metadata(dir.join(".")) {
        Ok(_) => Ok(dir),
        Err(source) => Err(CdError::Inaccessible { dir, source }),
    }
}

/// A path with `.` dropped and `..` applied to the text before it.
fn logical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests;
