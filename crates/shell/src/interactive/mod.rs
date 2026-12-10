//! The interactive session: read a line, run it, show how it went.
//!
//! The loop owns everything the engine leaves to its host: the prompt and
//! `PROMPT_COMMAND`, alias expansion, history, stopping a line on Ctrl-C,
//! the window size, the terminal's modes and ownership, signals, and
//! leaving.
//!
//! It runs on the thread that called [`crate::run`], outside the async
//! runtime, and enters the runtime for each engine call. The engine sits
//! behind an async mutex that is held while a line runs and never while one
//! is being read, so the editor's helpers can take it between keystrokes.

pub(crate) mod alias;
mod completer;
mod editor;
mod highlighter;
mod history;
pub(crate) mod interrupt;
mod prompt;
pub(crate) mod terminal;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use gpterminal_core::integration::ALIASES;
use gpterminal_ui::components::Status;
use gpterminal_ui::{Term, Theme};
use reedline::{KeyCode, KeyModifiers};
use tokio::runtime::Handle;

use crate::builtins::{Place, Tick, TickState};
use crate::engine::{
    Engine, HostBuiltin, INTERRUPTED, NAME, SharedEngine, TerminalOwnership, quote_word,
};
use editor::{Editor, Input};
use interrupt::Interrupt;
use prompt::{LinePrompt, View};
use terminal::{Modes, SavedModes, WindowSize};

/// A typed line that ran, and how it went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ran {
    /// The line as typed, before alias expansion.
    pub line: String,
    pub status: u8,
    pub duration: Duration,
}

/// What a [`LineHook`] decides about a typed line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineAction {
    /// The shell runs the line.
    Run,
    /// The line does not run. The next prompt opens with this text in the
    /// edit buffer, for the user to change, run or drop.
    Edit(String),
    /// The hook dealt with the line; nothing runs. With a status the line
    /// counts as a command that ended with it: `$?`, the prompt and
    /// [`Session::recent`] show it (130 for a line the user declined to
    /// run, say). Without one it leaves no trace.
    Handled(Option<u8>),
}

/// A line the user entered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Typed<'a> {
    /// The line as typed.
    pub text: &'a str,
    /// The line with its aliases written out: what the shell would run.
    pub expanded: &'a str,
}

/// Sees every typed line before the shell runs it.
///
/// A hook is called on the session's own thread, outside the async runtime
/// but inside its context: it may block, prompt, print, and wait for async
/// work with `tokio::runtime::Handle::current().block_on`. The terminal is
/// in its normal modes while a hook runs, so Ctrl-C raises SIGINT, which
/// [`Session::interrupted`] reports.
pub trait LineHook: Send {
    /// Whether `line` is the hook's own to deal with and not shell code
    /// (`? what's the largest file here`). Enter then hands the line over
    /// as it stands, where an open quote would otherwise ask for more
    /// input, and the editor does not colour it as a command. Called at
    /// every keystroke: it must be cheap and must not block.
    fn claims(&self, line: &str) -> bool {
        let _ = line;
        false
    }

    /// Called with a line that is not blank, after it went into the history.
    fn before_line(&mut self, line: Typed<'_>, session: &Session) -> LineAction;

    /// Called after a line has run, unless it ended the shell (`exit`).
    fn after_line(&mut self, ran: &Ran, session: &Session) {
        let _ = (ran, session);
    }
}

/// The hook, where the loop and the editor's helpers can both reach it.
pub(crate) type SharedHook = Arc<Mutex<Box<dyn LineHook>>>;

type KeyHandler = Box<dyn FnMut(&str, &Session) -> Option<String> + Send>;
type Registration = Box<dyn FnOnce(&mut Engine) + Send>;

/// What the rest of the program adds to an interactive session: a hook on
/// typed lines, builtins, and key bindings.
#[derive(Default)]
pub struct Extensions {
    line_hook: Option<Box<dyn LineHook>>,
    keys: Vec<(KeyModifiers, KeyCode, KeyHandler)>,
    builtins: Vec<Registration>,
}

impl Extensions {
    #[must_use]
    pub fn line_hook(mut self, hook: impl LineHook + 'static) -> Extensions {
        self.line_hook = Some(Box::new(hook));
        self
    }

    /// Adds a builtin, found like the engine's own (`type`, `help`, pipes
    /// and redirections work). One of the same name is replaced.
    #[must_use]
    pub fn builtin<B: HostBuiltin>(mut self, state: B::State) -> Extensions {
        self.builtins
            .push(Box::new(move |engine| engine.register::<B>(state)));
        self
    }

    /// Binds a key at the prompt, in emacs and vi modes. `pressed` gets the
    /// text being edited and returns what to replace it with, or `None` to
    /// leave it. It runs like a [`LineHook`].
    #[must_use]
    pub fn key(
        mut self,
        modifiers: KeyModifiers,
        code: KeyCode,
        pressed: impl FnMut(&str, &Session) -> Option<String> + Send + 'static,
    ) -> Extensions {
        self.keys.push((modifiers, code, Box::new(pressed)));
        self
    }

    pub(crate) fn register_builtins(&mut self, engine: &mut Engine) {
        for register in self.builtins.drain(..) {
            register(engine);
        }
    }
}

/// What hooks, key handlers and builtins may ask of the running session.
/// Clones share one session.
#[derive(Clone)]
pub struct Session {
    shared: Arc<Mutex<Shared>>,
    interrupt: Interrupt,
}

#[derive(Default)]
struct Shared {
    recent: VecDeque<Ran>,
    working_dir: PathBuf,
    prefill: Option<String>,
    note: Option<String>,
}

impl Session {
    /// How many lines [`Session::recent`] remembers.
    pub const RECENT: usize = 20;

    pub(crate) fn new(interrupt: Interrupt) -> Session {
        Session {
            shared: Arc::default(),
            interrupt,
        }
    }

    fn shared(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The lines that ran last, oldest first, with their exit statuses.
    pub fn recent(&self) -> Vec<Ran> {
        self.shared().recent.iter().cloned().collect()
    }

    /// The shell's working directory, as of the last line that ran.
    pub fn working_dir(&self) -> PathBuf {
        self.shared().working_dir.clone()
    }

    /// Opens the next prompt with `text` in the edit buffer. Nothing runs
    /// until the user presses Enter.
    pub fn prefill(&self, text: impl Into<String>) {
        self.shared().prefill = Some(text.into());
    }

    /// Shows a word on the right of the next prompt, until a line runs.
    pub fn set_note(&self, note: impl Into<String>) {
        self.shared().note = Some(note.into());
    }

    /// Resolves once the user has pressed Ctrl-C since the current line was
    /// entered (or the current key was pressed).
    pub async fn interrupted(&self) {
        self.interrupt.requested().await;
    }

    fn record(&self, ran: Ran) {
        let mut shared = self.shared();
        if shared.recent.len() == Self::RECENT {
            shared.recent.pop_front();
        }
        shared.recent.push_back(ran);
    }

    fn moved_to(&self, working_dir: PathBuf) {
        self.shared().working_dir = working_dir;
    }

    fn take_prefill(&self) -> Option<String> {
        self.shared().prefill.take()
    }

    fn note(&self) -> Option<String> {
        self.shared().note.clone()
    }

    fn clear_note(&self) {
        self.shared().note = None;
    }
}

/// A session whose shell is built and whose startup files have run.
pub(crate) struct Prepared {
    pub engine: Engine,
    pub term: Term,
    pub interrupt: Interrupt,
    pub window: WindowSize,
    pub session: Session,
    pub extensions: Extensions,
}

/// The aliases `gpterminal init` gives other shells (`gptchat`, `vibe`,
/// ...), pointing at this executable, and `quit`, which left the 3.x shell.
/// Defined before the user's startup files run, so those may change or
/// remove them.
pub(crate) fn define_own_aliases(engine: &mut Engine) {
    engine.define_alias("quit", String::from("exit"));
    let Ok(executable) = std::env::current_exe() else {
        return;
    };
    // Started through the `gptsh` link the executable would take the
    // subcommand for a script to run; the aliases name the file behind it.
    #[cfg(unix)]
    let executable = std::fs::canonicalize(&executable).unwrap_or(executable);
    let Some(executable) = executable.to_str() else {
        return;
    };
    let executable = quote_word(executable);
    for alias in &ALIASES {
        engine.define_alias(alias.name, format!("{executable} {}", alias.subcommand));
    }
}

/// Registers the interruption point, makes the engine run it before every
/// simple command, and lets Ctrl-C reach a line that waits in `read`.
pub(crate) fn install_tick(engine: &mut Engine, interrupt: &Interrupt, window: &WindowSize) {
    engine.register::<Tick>(TickState {
        interrupt: interrupt.clone(),
        window: window.clone(),
        place: Place::Session,
    });
    engine.run_before_every_command(Tick::NAME);
    let on_interrupt = interrupt.clone();
    engine.tell_of_interrupted_reads(move || on_interrupt.request());
}

struct Loop {
    engine: SharedEngine,
    term: Term,
    theme: Theme,
    interrupt: Interrupt,
    window: WindowSize,
    session: Session,
    saved_modes: SavedModes,
    /// The `PS1` whose failure to expand has been reported, so it is
    /// reported once.
    unusable_prompt: Option<String>,
}

/// Runs the session until the user leaves; returns the shell's exit status.
pub(crate) fn run(runtime: &Handle, prepared: Prepared) -> u8 {
    let Prepared {
        mut engine,
        term,
        interrupt,
        window,
        session,
        extensions,
    } = prepared;
    let _context = runtime.enter();

    let ownership = match TerminalOwnership::acquire() {
        Ok(ownership) => Some(ownership),
        Err(error) => {
            // Without the terminal the shell cannot hand it to a job and
            // take it back.
            engine.set_job_control(false);
            let _ = term
                .err()
                .show(&Status::caution(format!("job control is off: {error}")));
            None
        }
    };
    let saved_modes: SavedModes = Arc::new(Mutex::new(Modes::capture()));
    terminal::restore_terminal_on_panic(&saved_modes);

    if let Err(error) = engine.begin_session() {
        engine.report(&error);
    }
    session.moved_to(engine.working_dir().to_path_buf());
    let theme = term.err().theme();
    let engine: SharedEngine = Arc::new(tokio::sync::Mutex::new(engine));
    runtime.spawn(leave_on_hangup(
        engine.clone(),
        interrupt.clone(),
        saved_modes.clone(),
    ));

    let Extensions {
        line_hook, keys, ..
    } = extensions;
    let hook: Option<SharedHook> = line_hook.map(|hook| Arc::new(Mutex::new(hook)));
    let (bindings, mut handlers): (Vec<_>, Vec<_>) = keys
        .into_iter()
        .map(|(modifiers, code, handler)| ((modifiers, code), handler))
        .unzip();
    let mut editor = Editor::new(runtime, &engine, theme, bindings, hook.clone());

    let mut shell = Loop {
        engine,
        term,
        theme,
        interrupt,
        window,
        session,
        saved_modes,
        unusable_prompt: None,
    };

    let mut last: Option<Ran> = None;
    let status = loop {
        let (prompt, vi) = runtime.block_on(shell.before_prompt(last.as_ref()));
        editor.set_vi(vi);
        if let Some(text) = shell.session.take_prefill() {
            editor.set_buffer(&text);
        }
        let input = loop {
            match editor.read(&prompt) {
                Input::HostKey(index) => {
                    shell.interrupt.begin();
                    let buffer = editor.buffer();
                    if let Some(pressed) = handlers.get_mut(index)
                        && let Some(text) = pressed(&buffer, &shell.session)
                    {
                        editor.set_buffer(&text);
                    }
                    terminal::restore_modes(&shell.saved_modes);
                }
                Input::Nothing => {}
                input => break input,
            }
        };
        match input {
            Input::Line(line) if line.trim().is_empty() => last = None,
            Input::Line(line) => {
                shell.session.clear_note();
                shell.interrupt.begin();
                runtime.block_on(shell.remember(&line));
                let action = match &hook {
                    Some(hook) => {
                        let expanded = runtime.block_on(shell.written_out(&line));
                        let typed = Typed {
                            text: &line,
                            expanded: &expanded,
                        };
                        let action = lock(hook).before_line(typed, &shell.session);
                        // The hook may have run a prompt or a program of
                        // its own.
                        terminal::restore_modes(&shell.saved_modes);
                        action
                    }
                    None => LineAction::Run,
                };
                last = None;
                match action {
                    LineAction::Run => {
                        let (ran, exit) = runtime.block_on(shell.execute(line));
                        terminal::settle_modes(&shell.saved_modes, ran.status);
                        if exit {
                            break ran.status;
                        }
                        if let Some(hook) = &hook {
                            lock(hook).after_line(&ran, &shell.session);
                        }
                        last = Some(ran);
                    }
                    LineAction::Edit(text) => shell.session.prefill(text),
                    LineAction::Handled(Some(status)) => {
                        last = Some(runtime.block_on(shell.handled(line, status)));
                    }
                    LineAction::Handled(None) => {}
                }
            }
            // Ctrl-C at the prompt is a key, not a signal: the terminal is
            // in raw mode while a line is read.
            Input::Interrupted => {
                runtime.block_on(async { shell.engine.lock().await.set_last_status(INTERRUPTED) });
                last = None;
            }
            Input::End => {
                let _ = shell.term.err().line("exit");
                break runtime.block_on(async { shell.engine.lock().await.last_status() });
            }
            Input::Failed(error) => {
                let _ = shell.term.err().show(&Status::failure(format!(
                    "{NAME}: the terminal cannot be read: {error}"
                )));
                break 1;
            }
            Input::HostKey(_) | Input::Nothing => {}
        }
    };

    let status = runtime.block_on(shell.leave(status));
    drop(ownership);
    status
}

fn lock(hook: &SharedHook) -> std::sync::MutexGuard<'_, Box<dyn LineHook>> {
    hook.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Loop {
    /// What happens between a command and the next prompt: finished jobs
    /// are announced, `PROMPT_COMMAND` runs, the prompt is composed.
    async fn before_prompt(&mut self, last: Option<&Ran>) -> (LinePrompt, bool) {
        let mut engine = self.engine.lock().await;
        engine.announce_finished_jobs();
        self.window
            .refresh_now(|name, value| engine.set_var(name, value));

        // `PROMPT_COMMAND` and `PS1` are shell code and may hang; Ctrl-C
        // stops them like any line.
        self.interrupt.begin();
        let status = engine.last_status();
        if self
            .interrupt
            .guard(engine.run_prompt_command())
            .await
            .is_none()
        {
            engine.set_last_status(status);
        }
        let user = match self.interrupt.guard(engine.user_prompt()).await {
            Some(Ok(user)) => user,
            Some(Err(error)) => {
                let source = engine.var("PS1");
                if self.unusable_prompt != source {
                    let _ = self.term.err().show(&Status::caution(format!(
                        "PS1 cannot be shown ({error}); using the default prompt"
                    )));
                    self.unusable_prompt = source;
                }
                None
            }
            None => {
                engine.set_last_status(status);
                None
            }
        };
        engine.take_foreground();
        terminal::restore_modes(&self.saved_modes);

        let caps = self.term.err().caps();
        let note = self.session.note();
        let prompt = match user {
            Some(user) => LinePrompt::from_user(user, note.as_deref(), self.theme, &caps),
            None => {
                let home = engine.var("HOME").map(PathBuf::from);
                LinePrompt::default_for(
                    &View {
                        working_dir: engine.working_dir(),
                        home: home.as_deref(),
                        last,
                        note: note.as_deref(),
                    },
                    self.theme,
                    &caps,
                )
            }
        };
        (prompt, engine.vi_mode())
    }

    /// Puts a typed line in the history and on disk at once, so `exec`, a
    /// crash or a closed terminal lose nothing.
    async fn remember(&self, line: &str) {
        let mut engine = self.engine.lock().await;
        if let Err(error) = engine.add_history(line.trim_end_matches('\n')) {
            engine.report(&error);
        }
        let _ = engine.save_history();
    }

    /// The line with its aliases written out, for the hook to judge what
    /// would run.
    async fn written_out(&self, line: &str) -> String {
        let engine = self.engine.lock().await;
        if engine.substitutes_aliases() {
            alias::expand_fully(line, engine.aliases())
        } else {
            line.to_owned()
        }
    }

    /// Records a line the hook dealt with as a command that ended with
    /// `status`.
    async fn handled(&self, line: String, status: u8) -> Ran {
        self.engine.lock().await.set_last_status(status);
        let ran = Ran {
            line: line.trim_end().to_owned(),
            status,
            duration: Duration::ZERO,
        };
        self.session.record(ran.clone());
        ran
    }

    /// Runs one typed line. The flag says the line asked the shell to exit.
    async fn execute(&self, line: String) -> (Ran, bool) {
        let mut engine = self.engine.lock().await;
        // The window may have been resized while the line was edited.
        self.window
            .refresh_now(|name, value| engine.set_var(name, value));

        let before = engine.before_command_text().await;
        if !before.is_empty() {
            let _ = self.term.err().raw_bytes(before.as_bytes());
        }

        let expansion = if engine.substitutes_aliases() {
            alias::expand(&line, engine.aliases())
        } else {
            alias::Expansion {
                text: line.clone(),
                shadowed: Vec::new(),
            }
        };
        // A `trap ... DEBUG` typed since the last line replaced the tick.
        engine.run_before_every_command(Tick::NAME);
        let shadowed = engine.remove_aliases(&expansion.shadowed);

        let started = Instant::now();
        self.interrupt.begin();
        engine.begin_line();
        let finished = self
            .interrupt
            .guard(engine.run(expansion.text, NAME))
            .await
            // A line may end by itself right after Ctrl-C: it was its last
            // command, a `read`, that was interrupted.
            .filter(|_| !self.interrupt.is_requested());
        let duration = started.elapsed();
        engine.restore_aliases(shadowed);

        let (status, exit) = match finished {
            Some(Ok(outcome)) => (outcome.status, outcome.exit),
            Some(Err(error)) => {
                engine.report(&error);
                engine.set_last_status(1);
                (1, false)
            }
            None => {
                engine.set_last_status(INTERRUPTED);
                (INTERRUPTED, false)
            }
        };
        engine.take_foreground();
        engine.count_line(line.lines().count().max(1));

        let ran = Ran {
            line: line.trim_end().to_owned(),
            status,
            duration,
        };
        self.session.record(ran.clone());
        self.session.moved_to(engine.working_dir().to_path_buf());
        (ran, exit)
    }

    /// Ends the session: history, the EXIT trap, whose `exit N` decides the
    /// status.
    async fn leave(&self, status: u8) -> u8 {
        let mut engine = self.engine.lock().await;
        engine.end_session();
        if let Err(error) = engine.save_history() {
            let _ = self.term.err().show(&Status::caution(format!(
                "the history was not saved: {error}"
            )));
        }
        engine.set_last_status(status);
        self.interrupt.begin();
        if self.interrupt.guard(engine.run_exit_trap()).await.is_none() {
            return status;
        }
        engine.last_status()
    }
}

/// The terminal went away: save the history, pass the hangup on to the jobs
/// and leave with 128 + SIGHUP. The process exits from here because the
/// session's thread may be blocked reading a terminal that no longer
/// answers.
async fn leave_on_hangup(engine: SharedEngine, interrupt: Interrupt, saved_modes: SavedModes) {
    const HANGUP_STATUS: i32 = 129;
    /// How long the line that is running gets to stop.
    const GRACE: Duration = Duration::from_millis(500);

    // The engine's lock is held while a line runs; what it has started is
    // kept where no lock is needed.
    let children = engine.lock().await.children();
    terminal::hangup().await;
    // Stopping the line makes the shell the foreground group again, so the
    // group that has the terminal now is looked up first.
    let foreground = terminal::foreground_group();
    interrupt.request();
    let mut engine = tokio::time::timeout(GRACE, engine.lock()).await.ok();
    let groups = engine
        .as_ref()
        .map(|engine| engine.job_process_groups())
        .unwrap_or_default();
    terminal::hang_up_jobs(&groups, foreground, &children.running());
    if let Some(engine) = &mut engine {
        let _ = engine.save_history();
        let _ = tokio::time::timeout(GRACE, engine.run_exit_trap()).await;
    }
    // The shell may have been started from another one, which gets the
    // terminal back.
    terminal::release(&saved_modes);
    std::process::exit(HANGUP_STATUS);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ran(line: &str, status: u8) -> Ran {
        Ran {
            line: line.to_owned(),
            status,
            duration: Duration::from_millis(5),
        }
    }

    #[test]
    fn the_session_remembers_the_last_lines_oldest_first() {
        let session = Session::new(Interrupt::default());
        for index in 0..Session::RECENT + 3 {
            session.record(ran(&format!("echo {index}"), 0));
        }
        session.moved_to(PathBuf::from("/work"));
        let recent = session.recent();
        assert_eq!(recent.len(), Session::RECENT);
        assert_eq!(recent[0].line, "echo 3");
        assert_eq!(recent[Session::RECENT - 1].line, "echo 22");
        assert_eq!(session.working_dir(), PathBuf::from("/work"));
    }

    #[test]
    fn a_prefill_is_used_once_and_a_note_until_cleared() {
        let session = Session::new(Interrupt::default());
        session.prefill("git status");
        session.set_note("fix");
        assert_eq!(session.take_prefill().as_deref(), Some("git status"));
        assert_eq!(session.take_prefill(), None);
        assert_eq!(session.note().as_deref(), Some("fix"));
        session.clear_note();
        assert_eq!(session.note(), None);
    }

    #[tokio::test]
    async fn the_session_reports_an_interrupt() {
        let interrupt = Interrupt::default();
        let session = Session::new(interrupt.clone());
        interrupt.begin();
        interrupt.request();
        session.interrupted().await;
    }
}
