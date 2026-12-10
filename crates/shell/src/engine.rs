//! The shell engine: a bash-compatible interpreter (`brush-core`) behind the
//! types of this module. Nothing outside it names an engine type, so an
//! engine upgrade is made here.
//!
//! The engine has no process of its own: subshells, pipeline stages and
//! `cmd &` are tasks inside this process, and the working directory is a
//! field of the shell, not the process's. Code outside the engine asks
//! [`Engine::working_dir`], never `std::env::current_dir`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use brush_builtins::{BuiltinSet, ShellBuilderExt as _};
use brush_core::env::{EnvironmentLookup, EnvironmentScope};
use brush_core::extensions::{ErrorFormatter, ShellExtensionsImpl};
use brush_core::openfiles::{OpenFile, OpenFiles};
use brush_core::traps::TrapSignal;
use brush_core::variables::ShellValueLiteral;
use brush_core::{
    ExecutionParameters, ExecutionResult, ProcessGroupPolicy, ProfileLoadBehavior, RcLoadBehavior,
    ShellValue, ShellVariable, SourceInfo,
};

mod builtin;
mod complete;
mod highlight;
mod history;
mod launch;
mod lex;
mod read;
// The engine's tests run shell code that uses Unix programs and paths. On
// Windows the engine is a preview that has only been type-checked here.
#[cfg(all(test, unix))]
mod tests;

pub use builtin::{BuiltinCall, HostBuiltin};
pub(crate) use highlight::TokenKind;
pub(crate) use history::{HistoryEntry, HistoryFilter, HistoryQuery};
pub(crate) use launch::Children;
pub(crate) use lex::{Lexeme, MAX_NESTING, Outline, Role, substitutions, tokenize};

/// The name the shell gives itself in `$0` and in its messages.
pub const NAME: &str = "gptsh";

/// 128 + SIGINT: what a command killed by Ctrl-C leaves in `$?`.
pub(crate) const INTERRUPTED: u8 = 130;

type Extensions = ShellExtensionsImpl<Voice, launch::Launcher, launch::Tasks>;
type Shell = brush_core::Shell<Extensions>;

/// Engine errors read `gptsh: ...`, as a shell's do, not `error: ...`.
#[derive(Clone, Default)]
struct Voice;

impl ErrorFormatter for Voice {
    fn format_error(
        &self,
        error: &brush_core::Error,
        _shell: &brush_core::Shell<impl brush_core::ShellExtensions>,
    ) -> String {
        // A syntax error names where the text came from, and a typed line
        // comes from the shell itself: say `gptsh:` once.
        let message = error.to_string();
        if message.starts_with(&format!("{NAME}: ")) {
            format!("{message}\n")
        } else {
            format!("{NAME}: {message}\n")
        }
    }
}

/// The engine refused or failed outside a command it could attach a status
/// to.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct EngineError(String);

impl From<brush_core::Error> for EngineError {
    fn from(error: brush_core::Error) -> Self {
        // The engine's message names what failed; why is in the cause
        // (`No such file or directory`).
        let mut message = error.to_string();
        let mut cause = std::error::Error::source(&error);
        while let Some(error) = cause {
            let text = error.to_string();
            if !message.contains(&text) {
                message.push_str(": ");
                message.push_str(&text);
            }
            cause = error.source();
        }
        EngineError(message)
    }
}

impl From<std::io::Error> for EngineError {
    fn from(error: std::io::Error) -> Self {
        EngineError(error.to_string())
    }
}

/// The `set` options a shell can be started with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Flags {
    /// `-e`
    pub errexit: bool,
    /// `-u`
    pub nounset: bool,
    /// `-x`
    pub xtrace: bool,
    /// `-v`
    pub verbose: bool,
    /// `-f`
    pub noglob: bool,
    /// `-n`
    pub noexec: bool,
}

/// How to build a shell.
#[derive(Debug, Default)]
pub(crate) struct Start {
    /// `$0`.
    pub name: String,
    /// `$1` and on.
    pub args: Vec<String>,
    pub login: bool,
    /// `$-` contains `i` and startup files see an interactive shell.
    pub interactive: bool,
    /// The shell runs children in their own process groups and hands them
    /// the terminal. Only a shell that owns the terminal may do that.
    pub job_control: bool,
    pub command_string: bool,
    pub commands_from_stdin: bool,
    pub flags: Flags,
    /// Standard input as one unbuffered descriptor shared with every command
    /// the shell runs. Script text arriving on stdin must not be read ahead
    /// through a buffer: what `read` or `cat` inside the script should get
    /// would be swallowed.
    pub stdin: Option<std::fs::File>,
}

/// What running some text did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Outcome {
    pub status: u8,
    /// The text asked the shell to exit (`exit`, or a fatal error in a
    /// non-interactive shell).
    pub exit: bool,
}

impl From<ExecutionResult> for Outcome {
    fn from(result: ExecutionResult) -> Self {
        Outcome {
            status: u8::from(result.exit_code),
            exit: result.is_exit(),
        }
    }
}

/// `PS1`, the right prompt and `PS2` as the user set them, expanded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UserPrompt {
    pub left: String,
    pub right: String,
    pub continuation: String,
}

pub(crate) struct Engine {
    shell: Shell,
    /// `PS1` as it stood before the user's own startup files ran: the
    /// engine's default, or what the system-wide profile made of it.
    stock_prompt: Option<String>,
}

pub(crate) type SharedEngine = Arc<tokio::sync::Mutex<Engine>>;

impl Engine {
    /// Builds the shell without running any startup file.
    pub(crate) async fn start(start: Start) -> Result<Engine, EngineError> {
        let fds = start
            .stdin
            .map(|file| HashMap::from([(OpenFiles::STDIN_FD, OpenFile::from(file))]));

        let mut shell = brush_core::Shell::builder_with_extensions::<Extensions>()
            .default_builtins(BuiltinSet::BashMode)
            .login(start.login)
            .interactive(start.interactive)
            .command_string_mode(start.command_string)
            .read_commands_from_stdin(start.commands_from_stdin)
            // With both left at their defaults the engine refuses to build a
            // plain shell when `BASH_ENV` is set. Startup files are sourced
            // by `startup`, in its own order.
            .profile(ProfileLoadBehavior::Skip)
            .rc(RcLoadBehavior::Skip)
            // The engine reads the environment as Unicode text and panics
            // on an entry that is not. `inherit_environment` takes it over
            // instead.
            .do_not_inherit_env(true)
            .exit_on_nonzero_command_exit(start.flags.errexit)
            .treat_unset_variables_as_error(start.flags.nounset)
            .print_commands_and_arguments(start.flags.xtrace)
            .verbose(start.flags.verbose)
            .disable_pathname_expansion(start.flags.noglob)
            .do_not_execute_commands(start.flags.noexec)
            .shell_name(start.name)
            .shell_args(start.args)
            .shell_product_display_str(format!("{NAME} {}", env!("CARGO_PKG_VERSION")))
            .maybe_fds(fds)
            .maybe_working_dir(starting_dir())
            .build()
            .await?;
        shell.options_mut().enable_job_control = start.job_control;
        inherit_environment(&mut shell);
        let mut engine = Engine {
            shell,
            stock_prompt: None,
        };
        engine.take_stock_of_the_prompt();
        Ok(engine)
    }

    fn startup_params(&self) -> brush_core::ExecutionParameters {
        // Startup files run before the shell owns the terminal: their
        // commands stay in the shell's process group.
        let mut params = self.shell.default_exec_params();
        params.process_group_policy = ProcessGroupPolicy::SameProcessGroup;
        params
    }

    /// The system-wide file a login shell sources first (`/etc/profile`),
    /// where the platform has one.
    pub(crate) fn system_profile() -> Option<&'static Path> {
        brush_core::sys::fs::get_system_profile_path()
    }

    /// Remembers the present `PS1` as not the user's own. A prompt counts
    /// as chosen by the user once it differs from this.
    ///
    /// `PS1` stays set while startup files run, because they test it to
    /// see whether the shell is interactive (`[ -z "$PS1" ] && return`).
    /// And what a system-wide profile assigns (macOS gives every bash a
    /// `host:dir user$` prompt in `/etc/bashrc`) is not a choice of the
    /// user's either.
    pub(crate) fn take_stock_of_the_prompt(&mut self) {
        self.stock_prompt = self.var("PS1");
    }

    /// Sources a startup file. `exit` in it does not end the shell.
    pub(crate) async fn source_file(&mut self, path: &Path) -> Result<(), EngineError> {
        let params = self.startup_params();
        if let Ok(text) = std::fs::read_to_string(path) {
            check_nesting(&text)?;
            // The engine parses a file whole and runs none of it when any
            // of it is wrong. One typo must not cost the user their PATH
            // and every alias.
            if self.shell.parse_string(text.as_str()).is_err() {
                return self.source_up_to_the_error(&text, path, &params).await;
            }
        }
        let _ = self
            .shell
            .source_script(path, std::iter::empty::<String>(), &params)
            .await?;
        Ok(())
    }

    /// Runs a file that does not parse the way bash reads one: command by
    /// command, up to the one that is wrong, which the engine reports.
    async fn source_up_to_the_error(
        &mut self,
        text: &str,
        path: &Path,
        params: &ExecutionParameters,
    ) -> Result<(), EngineError> {
        let origin = SourceInfo::from(path.display().to_string().as_str());
        let mut pending = Pending::default();
        let mut lines = text.split_inclusive('\n');
        loop {
            let program = match lines.next() {
                Some(line) => match pending.push(line, self) {
                    Some(program) => program,
                    None => continue,
                },
                None if pending.is_empty() => return Ok(()),
                None => pending.take(),
            };
            let wrong = self.shell.parse_string(program.as_str()).is_err();
            let result = self.shell.run_string(program, &origin, params).await?;
            if wrong || !result.is_normal_flow() {
                return Ok(());
            }
        }
    }

    /// Reads the file `HISTFILE` names into the history list. Called once
    /// the startup files have run, since they may change `HISTFILE`.
    pub(crate) async fn load_history(&mut self) -> Result<(), EngineError> {
        self.shell
            .load_config(&ProfileLoadBehavior::Skip, &RcLoadBehavior::Skip)
            .await?;
        Ok(())
    }

    /// Runs `-c` text and the EXIT trap.
    pub(crate) async fn run_command_string(
        &mut self,
        command: String,
    ) -> Result<Outcome, EngineError> {
        check_nesting(&command)?;
        Ok(self.shell.run_dash_c_command(command).await?.into())
    }

    /// Runs a script file and the EXIT trap.
    pub(crate) async fn run_script(
        &mut self,
        path: &Path,
        args: Vec<String>,
    ) -> Result<Outcome, EngineError> {
        if let Ok(text) = std::fs::read_to_string(path) {
            check_nesting(&text)?;
        }
        Ok(self.shell.run_script(path, args.into_iter()).await?.into())
    }

    /// Runs text as a program. `origin` names it in error messages.
    pub(crate) async fn run(&mut self, text: String, origin: &str) -> Result<Outcome, EngineError> {
        check_nesting(&text)?;
        let params = self.shell.default_exec_params();
        let result = self
            .shell
            .run_string(text, &SourceInfo::from(origin), &params)
            .await?;
        Ok(result.into())
    }

    /// Prints an error the way the engine prints its own.
    pub(crate) fn report(&self, error: &EngineError) {
        use std::io::Write as _;
        let _ = writeln!(self.shell.stderr(), "{NAME}: {error}");
    }

    /// Runs the EXIT trap.
    pub(crate) async fn run_exit_trap(&mut self) {
        if let Err(error) = self.shell.on_exit().await {
            self.report(&error.into());
        }
    }

    /// Whether `text` is an unfinished program: an open quote, an unclosed
    /// compound command, a here-document without its end, a trailing
    /// backslash.
    pub(crate) fn needs_more_input(&self, text: &str) -> bool {
        use brush_parser::ParseError;
        let outline = tokenize(text).map(|tokens| Outline::of(&tokens));
        // The parser recurses once per level of nesting. Text beyond the
        // limit is not given to it; `run` refuses it with a message.
        if outline
            .as_ref()
            .is_some_and(|outline| outline.deepest() > MAX_NESTING)
        {
            return false;
        }
        // The parser reports a stray `fi` or `)` the way it reports text
        // that stops early. Nothing typed after a closing word that closes
        // nothing can make the text a program.
        let stray_closer = outline.is_some_and(|outline| outline.has_stray_closer());
        let unfinished = |error: &ParseError| match error {
            ParseError::Tokenizing { inner, .. } => inner.is_incomplete(),
            ParseError::ParsingAtEndOfInput => !stray_closer,
            _ => false,
        };
        match self.shell.parse_string(text) {
            Err(error) => unfinished(&error),
            Ok(_) => {
                // The tokenizer drops a trailing backslash-newline silently.
                let Some(without_newline) = text.strip_suffix('\n') else {
                    return false;
                };
                without_newline.ends_with('\\')
                    && self
                        .shell
                        .parse_string(without_newline)
                        .is_err_and(|error| unfinished(&error))
            }
        }
    }

    pub(crate) fn var(&self, name: &str) -> Option<String> {
        self.shell.env_str(name).map(|value| value.into_owned())
    }

    /// Sets a global variable, keeping the attributes it has (a user may
    /// have exported it).
    pub(crate) fn set_var(&mut self, name: &str, value: &str) {
        set_var(&mut self.shell, name, value);
    }

    pub(crate) fn unset_var(&mut self, name: &str) {
        let _ = self.shell.env_mut().unset(name);
    }

    pub(crate) fn working_dir(&self) -> &Path {
        self.shell.working_dir()
    }

    pub(crate) fn last_status(&self) -> u8 {
        self.shell.last_exit_status()
    }

    pub(crate) fn set_last_status(&mut self, status: u8) {
        self.shell.set_last_exit_status(status);
    }

    pub(crate) fn aliases(&self) -> &HashMap<String, String> {
        self.shell.aliases()
    }

    pub(crate) fn define_alias(&mut self, name: &str, value: String) {
        self.shell.aliases_mut().insert(name.to_owned(), value);
    }

    /// Whether aliases are in use (`shopt expand_aliases`).
    pub(crate) fn substitutes_aliases(&self) -> bool {
        self.shell.options().expand_aliases
    }

    /// Takes the named aliases out of the table and returns them, for
    /// [`Engine::restore_aliases`].
    pub(crate) fn remove_aliases(&mut self, names: &[String]) -> Vec<(String, String)> {
        let aliases = self.shell.aliases_mut();
        names
            .iter()
            .filter_map(|name| aliases.remove_entry(name))
            .collect()
    }

    /// Puts aliases back, except where one of the same name has been
    /// defined since.
    pub(crate) fn restore_aliases(&mut self, removed: Vec<(String, String)>) {
        let aliases = self.shell.aliases_mut();
        for (name, value) in removed {
            aliases.entry(name).or_insert(value);
        }
    }

    /// `set -o vi` is in effect.
    pub(crate) fn vi_mode(&self) -> bool {
        self.shell.options().vi_mode
    }

    /// Whether the engine gives the programs it starts process groups of
    /// their own and the terminal.
    pub(crate) fn job_control(&self) -> bool {
        self.shell.options().enable_job_control
    }

    pub(crate) fn set_job_control(&mut self, on: bool) {
        self.shell.options_mut().enable_job_control = on;
    }

    /// Marks the point where shell code starts to run for the loop: a typed
    /// line, `PROMPT_COMMAND`, the prompt.
    ///
    /// The tick takes status 130 with a 130 in `PIPESTATUS` for a command
    /// Ctrl-C has just killed. A 130 left by an earlier line would look the
    /// same to it, so that line's `PIPESTATUS` is forgotten here. `$?`, which
    /// is what prompts and scripts read, stays.
    pub(crate) fn begin_line(&mut self) {
        if self.shell.last_exit_status() == INTERRUPTED {
            let statuses = self.shell.last_pipeline_statuses_mut();
            statuses.clear();
            statuses.push(0);
        }
    }

    /// The processes this shell has started.
    pub(crate) fn children(&self) -> Children {
        self.shell.process_launcher().children.clone()
    }

    /// Gives `&` jobs what a shell that is about to exit owes them.
    ///
    /// The engine runs a job as a task inside this process. A job that is
    /// one program (`server &`) has started it once its task has run for
    /// the first time, and the program outlives the shell as it does under
    /// bash. Any other job (`(sleep 1; touch done) &`) is shell code that
    /// dies with the process, so it is waited for.
    pub(crate) async fn settle_jobs(&mut self) {
        while !self.shell.task_spawner().all_started() {
            tokio::task::yield_now().await;
        }
        let inside: Vec<usize> = self
            .shell
            .jobs()
            .jobs
            .iter()
            .enumerate()
            .filter(|(_, job)| self.runs_inside_the_shell(&job.command_line))
            .map(|(index, _)| index)
            .collect();
        for index in inside {
            if let Some(job) = self.shell.jobs_mut().jobs.get_mut(index) {
                let _ = job.wait().await;
            }
        }
    }

    /// Whether a job's text is more than programs joined by pipes: a
    /// compound command, a list, a function, a builtin.
    fn runs_inside_the_shell(&self, job: &str) -> bool {
        let Some(tokens) = tokenize(job) else {
            return true;
        };
        let mut outline = Outline::default();
        for token in &tokens {
            let program = match outline.feed(token) {
                Role::CommandName => {
                    let name = token.text.as_str();
                    name.bytes().all(|byte| !b"$`'\"\\*?[".contains(&byte))
                        && self.shell.funcs().get(name).is_none()
                        && self.shell.builtins().get(name).is_none()
                }
                Role::Other => !matches!(
                    token.text.as_str(),
                    ";" | "&" | "&&" | "||" | "\n" | "!" | "time"
                ),
            };
            if !program || outline.deepest() > 0 {
                return true;
            }
        }
        false
    }

    pub(crate) fn begin_session(&mut self) -> Result<(), EngineError> {
        Ok(self.shell.start_interactive_session()?)
    }

    pub(crate) fn end_session(&mut self) {
        let _ = self.shell.end_interactive_session();
    }

    /// Prints `[1]+ Done ...` for background jobs that have finished.
    pub(crate) fn announce_finished_jobs(&mut self) {
        if let Err(error) = self.shell.check_for_completed_jobs() {
            self.report(&error.into());
        }
    }

    /// Makes the shell's process group the terminal's foreground group
    /// again. A run that was cancelled never got to do it.
    pub(crate) fn take_foreground(&self) {
        let _ = brush_core::sys::terminal::move_self_to_foreground();
    }

    /// Tells the engine a typed line of `lines` lines has run, for `$LINENO`
    /// and the `\#` prompt escape.
    pub(crate) fn count_line(&mut self, lines: usize) {
        self.shell.increment_interactive_line_offset(lines);
    }

    /// Runs `PROMPT_COMMAND`: a string is one command, an array one command
    /// per element. `$?`, `PIPESTATUS` and `$_` look untouched afterwards.
    pub(crate) async fn run_prompt_command(&mut self) {
        let commands: Vec<String> = match self.shell.env_var("PROMPT_COMMAND").map(|v| v.value()) {
            Some(ShellValue::String(command)) => vec![command.clone()],
            Some(ShellValue::IndexedArray(commands)) => commands.values().cloned().collect(),
            _ => Vec::new(),
        };
        for command in commands {
            let saved = self.shell.save_command_status();
            self.begin_line();
            let result = self.run(command, "PROMPT_COMMAND").await;
            self.shell.restore_command_status(saved);
            if let Err(error) = result {
                self.report(&error);
            }
        }
    }

    /// The prompt the user asked for: `PS1` once it is not the stock one
    /// any more, with `PS2`. An error means it cannot be expanded (the
    /// engine does not know `\!`, for one).
    pub(crate) async fn user_prompt(&mut self) -> Result<Option<UserPrompt>, EngineError> {
        let chosen = self.var("PS1");
        if chosen.is_none() || chosen == self.stock_prompt {
            return Ok(None);
        }
        // A prompt may run commands (`$(git branch)`); what they leave
        // behind is not for the next line to see.
        let saved = self.shell.save_command_status();
        self.begin_line();
        let composed = self.compose_user_prompt().await;
        self.shell.restore_command_status(saved);
        composed.map(Some)
    }

    async fn compose_user_prompt(&mut self) -> Result<UserPrompt, EngineError> {
        Ok(UserPrompt {
            left: self.shell.compose_prompt().await?,
            right: self.shell.compose_alt_side_prompt().await?,
            continuation: self.shell.compose_continuation_prompt().await?,
        })
    }

    /// `PS0`, expanded: what to print after a line is read and before it
    /// runs.
    pub(crate) async fn before_command_text(&mut self) -> String {
        self.shell.compose_precmd_prompt().await.unwrap_or_default()
    }

    /// Makes the engine run `builtin` before every simple command (the DEBUG
    /// trap), in functions and subshells too. A DEBUG trap of the user's own
    /// is handed to the builtin as its argument, to run after it: run by
    /// the builtin, it sees `$?` as the command before it left it.
    pub(crate) fn run_before_every_command(&mut self, builtin: &str) {
        let current = self
            .shell
            .traps()
            .get_handler(TrapSignal::Debug)
            .map(|handler| handler.command.clone());
        let command = match current {
            Some(command) if command == builtin || command.starts_with(&format!("{builtin} ")) => {
                return;
            }
            Some(command) => format!("{builtin} {}", quote_word(&command)),
            None => builtin.to_owned(),
        };
        self.shell
            .traps_mut()
            .register_handler(TrapSignal::Debug, command, SourceInfo::from(NAME));
        self.shell
            .options_mut()
            .shell_functions_inherit_debug_and_return_traps = true;
    }

    /// Process groups of the jobs the shell knows (stopped, or running in
    /// the background as real processes).
    pub(crate) fn job_process_groups(&self) -> Vec<i32> {
        self.shell
            .jobs()
            .jobs
            .iter()
            .filter_map(brush_core::jobs::Job::process_group_id)
            .collect()
    }
}

/// Lines read so far toward one complete program.
///
/// Whether text is complete is the parser's to say, and asking it after
/// every line of a long function body costs the square of its length. The
/// outline of what is open is kept from line to line instead, and the parser
/// is asked only when nothing is.
#[derive(Default)]
pub(crate) struct Pending {
    text: String,
    /// How much of `text` the outline has seen. What follows did not
    /// tokenise yet: a quote or a here-document is still open.
    outlined: usize,
    outline: Outline,
}

impl Pending {
    /// Adds a line, line break included. Returns the program once the lines
    /// form one.
    pub(crate) fn push(&mut self, line: &str, engine: &Engine) -> Option<String> {
        self.text.push_str(line);
        let tokens = tokenize(&self.text[self.outlined..])?;
        for token in &tokens {
            self.outline.feed(token);
        }
        self.outlined = self.text.len();
        let open = !self.outline.is_closed() && !self.outline.has_stray_closer();
        if open || engine.needs_more_input(&self.text) {
            return None;
        }
        Some(self.take())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// The lines as they stand, for input that ended before they formed a
    /// program.
    pub(crate) fn take(&mut self) -> String {
        self.outlined = 0;
        self.outline = Outline::default();
        std::mem::take(&mut self.text)
    }
}

/// Refuses text that nests more deeply than the engine can follow.
fn check_nesting(text: &str) -> Result<(), EngineError> {
    let too_deep =
        tokenize(text).is_some_and(|tokens| Outline::of(&tokens).deepest() > MAX_NESTING);
    if too_deep {
        return Err(EngineError(format!(
            "commands are nested more than {MAX_NESTING} deep"
        )));
    }
    Ok(())
}

/// Takes over the process environment the way the engine does when it is
/// left to: every variable exported, the functions an ancestor shell
/// exported defined. An entry that is not Unicode cannot be held in a shell
/// variable and is left out.
///
/// The engine has set its own variables by now. What it computes (`PWD`,
/// `UID`, `RANDOM`, ...) is kept; what it only gives a default is replaced.
fn inherit_environment(shell: &mut Shell) {
    const DEFAULTED: [&str; 6] = ["PATH", "SHELL", "PS1", "PS2", "PS4", "_"];

    let mut history_file = false;
    for (name, value) in std::env::vars_os() {
        let (Ok(name), Ok(mut value)) = (name.into_string(), value.into_string()) else {
            continue;
        };
        if let Some(function) = name
            .strip_prefix("BASH_FUNC_")
            .and_then(|name| name.strip_suffix("%%"))
        {
            if shell.define_func_from_str(function, &value).is_ok()
                && let Some(function) = shell.func_mut(function)
            {
                function.export();
            }
            continue;
        }
        match name.as_str() {
            // As in bash, the directory before this one is not inherited.
            "OLDPWD" => continue,
            "SHLVL" => value = (value.parse::<u32>().unwrap_or(0).saturating_add(1)).to_string(),
            "HISTFILE" => history_file = true,
            _ if shell.env().is_set(&name) && !DEFAULTED.contains(&name.as_str()) => continue,
            _ => {}
        }
        let mut variable = ShellVariable::new(ShellValue::String(value));
        variable.export();
        let _ = shell.env_mut().set_global(name, variable);
    }
    // The engine's default history file (`~/.brush_history`) is not this
    // shell's.
    if !history_file {
        let _ = shell.env_mut().unset("HISTFILE");
    }
}

/// The directory the shell starts in, when it is not simply the process's.
///
/// As in bash, `PWD` from the environment is kept when it names the
/// directory the process is in: a home reached through a symbolic link
/// keeps the name its owner knows. And a working directory that is gone
/// (deleted under a terminal that is still open), which the engine would
/// refuse to start in, is replaced by the home directory.
fn starting_dir() -> Option<PathBuf> {
    use std::path::Component;

    let Ok(physical) = std::env::current_dir() else {
        return Some(std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from));
    };
    let logical = PathBuf::from(std::env::var_os("PWD")?);
    let spelled_out = logical.is_absolute()
        && !logical
            .components()
            .any(|part| matches!(part, Component::CurDir | Component::ParentDir));
    let same_place =
        || Some(std::fs::canonicalize(&logical).ok()? == std::fs::canonicalize(&physical).ok()?);
    (logical != physical && spelled_out && same_place() == Some(true)).then_some(logical)
}

fn set_var(shell: &mut Shell, name: &str, value: &str) {
    let _ = shell.env_mut().update_or_add(
        name,
        ShellValueLiteral::Scalar(value.to_owned()),
        |_| Ok(()),
        EnvironmentLookup::Anywhere,
        EnvironmentScope::Global,
    );
}

/// Quotes `text` so the shell reads it back as one word.
pub(crate) fn quote_word(text: &str) -> String {
    let plain = !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '+' | ':'));
    if plain {
        return text.to_owned();
    }
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('\'');
    for c in text.chars() {
        if c == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(c);
        }
    }
    quoted.push('\'');
    quoted
}

/// The shell owns the terminal while this lives: it leads its own process
/// group, that group is the terminal's foreground group, and SIGTTOU is
/// ignored so the shell can take the terminal back after each job. Dropping
/// it gives the terminal back to whoever had it.
pub(crate) struct TerminalOwnership {
    _control: brush_core::terminal::TerminalControl,
}

impl TerminalOwnership {
    pub(crate) fn acquire() -> Result<TerminalOwnership, EngineError> {
        Ok(TerminalOwnership {
            _control: brush_core::terminal::TerminalControl::acquire()?,
        })
    }
}
