//! What stands between a model's command line and a process, for `run`,
//! `vibe`, `fix`, `risk` and `gptdo`: the local policy that classifies the
//! line and the runner that starts it once it is authorised, both set up
//! from the settings (interpreter, time limit, hooks, policy switch).
//!
//! A command runs one of two ways. Attended, it has the terminal: its output
//! is its own, it may ask the user something, and it is not timed. Captured,
//! it has no terminal and a time limit; what it prints is shown as it
//! arrives and kept for whoever needs it afterwards (a model that plans the
//! next step, a report).

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use gpterminal_core::Failure;
use gpterminal_core::error::exit;
use gpterminal_exec::{
    Authorized, CdError, Exit, Interpreter, Policy, RunError, RunEvent, RunOutput, Runner, Stdin,
    Termination, Verdict,
};
use gpterminal_ui::Term;
use gpterminal_ui::components::Status;

use crate::context::Ctx;

/// The number of SIGINT, on every Unix.
const INTERRUPT: i32 = 2;

/// Where the output of a captured command is shown while it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Live {
    /// Standard output: the command's output is the result.
    Out,
    /// Standard error: standard output is kept for a report.
    Err,
    /// Nowhere: the user has seen this output once already.
    Hidden,
}

pub(crate) struct Executor {
    policy: Policy,
    runner: Runner,
    time_limit: Option<Duration>,
}

impl Executor {
    pub(crate) fn new(ctx: &Ctx) -> Executor {
        let shell = ctx.env.get("SHELL");
        let interpreter = Interpreter::for_model(shell.as_deref());
        Executor {
            policy: Policy::new(interpreter.dialect()).relaxed(ctx.settings.exec_policy_relaxed()),
            runner: Runner::new(interpreter)
                .timeout(ctx.settings.command_timeout())
                .hooks(
                    ctx.settings.hooks().clone(),
                    Interpreter::for_user(shell.as_deref()),
                ),
            time_limit: ctx.settings.command_timeout(),
        }
    }

    /// The name of the program that runs the commands, as a model is told it.
    pub(crate) fn interpreter(&self) -> &str {
        self.runner.interpreter().name()
    }

    pub(crate) fn classify(&self, line: &str) -> Verdict {
        self.policy.classify(line)
    }

    /// The time limit of a captured command.
    pub(crate) fn time_limit(&self) -> Option<Duration> {
        self.time_limit
    }

    /// Runs `command` on the user's terminal, with `input` as its standard
    /// input when there is some.
    ///
    /// The command shares the terminal, so a Ctrl-C reaches it directly and
    /// it decides what that means: a pager quits, a REPL drops its line, a
    /// build dies. This process gets the same signal and leaves it to the
    /// command for as long as it runs. SIGTERM and SIGHUP still stop both.
    pub(crate) async fn attended(
        &self,
        ctx: &Ctx,
        command: &Authorized,
        input: Option<Vec<u8>>,
    ) -> Result<Exit, RunError> {
        let hooks = HookFailures::default();
        let mut run = self
            .runner
            .command(command)
            .cancel(ctx.interrupts.token())
            .on_event(hooks.sink());
        if let Some(bytes) = input {
            run = run.stdin(Stdin::Bytes(bytes));
        }
        let running = run.interactive();
        tokio::pin!(running);
        let stopping = ctx.interrupts.token();
        let mut scope = ctx.interrupts.scope();
        let exit = loop {
            let interrupt = scope.token();
            tokio::select! {
                exit = &mut running => break exit,
                () = interrupt.cancelled(), if !stopping.is_cancelled() => {
                    // The new scope is opened before the old one is let go,
                    // so no Ctrl-C falls between them and stops the command
                    // from here.
                    scope = ctx.interrupts.scope();
                }
            }
        };
        drop(scope);
        if matches!(&exit, Ok(exit) if exit.signal == Some(INTERRUPT)) {
            // The terminal echoed `^C` and the command left the line open.
            let _ = ctx.term.err().blank();
        }
        hooks.show(&ctx.term);
        exit
    }

    /// Runs `command` without a terminal, in `dir` when one is given, and
    /// shows what it prints on `live` as it arrives.
    pub(crate) async fn captured(
        &self,
        ctx: &Ctx,
        command: &Authorized,
        dir: Option<&Path>,
        live: Live,
    ) -> Result<RunOutput, RunError> {
        let hooks = HookFailures::default();
        let shown = LiveOutput::new(ctx.term.clone(), live);
        let mut run = self
            .runner
            .command(command)
            .cancel(ctx.interrupts.token())
            .on_event({
                let (hooks, shown) = (hooks.clone(), shown.clone());
                move |event| match event {
                    RunEvent::Output(bytes) => shown.write(bytes),
                    RunEvent::Hook(report) => hooks.note(report.failure()),
                }
            });
        if let Some(dir) = dir {
            run = run.current_dir(dir);
        }
        let finished = run.output().await;
        if live != Live::Hidden && stopped_from_the_keyboard(ctx, &finished) {
            // The terminal echoed `^C` behind whatever the command printed
            // last. A caller that hides the output has a spinner on that
            // line and clears it.
            let _ = ctx.term.err().blank();
        } else {
            shown.end_line();
        }
        hooks.show(&ctx.term);
        finished
    }

    /// Applies `command` to the working directory `dir` that a caller keeps
    /// between commands. `None` says the line is not a lone `cd`: run it
    /// with [`Executor::captured`]. Otherwise the answer is the directory
    /// to keep, or why there is none; `home` and `previous` are where `cd`
    /// and `cd -` lead.
    pub(crate) async fn change_directory(
        &self,
        ctx: &Ctx,
        command: &Authorized,
        dir: &Path,
        home: Option<&Path>,
        previous: Option<&Path>,
    ) -> Result<Option<Result<PathBuf, CdError>>, RunError> {
        let hooks = HookFailures::default();
        let moved = self
            .runner
            .command(command)
            .current_dir(dir)
            .cancel(ctx.interrupts.token())
            .on_event(hooks.sink())
            .change_directory(home, previous)
            .await;
        hooks.show(&ctx.term);
        moved
    }
}

/// Whether Ctrl-C at a terminal ended the captured run `finished`. SIGTERM
/// and SIGHUP stop a run too, and the terminal writes nothing for those.
fn stopped_from_the_keyboard(ctx: &Ctx, finished: &Result<RunOutput, RunError>) -> bool {
    matches!(finished, Err(error) if error.is_cancelled())
        && ctx.interrupts.stopped_by() == Some(Termination::Interrupt)
        && ctx.term.err().caps().tty
}

/// A run that did not happen or did not finish, as the error a command
/// returns: an interruption says nothing more, a command that could not be
/// started says why.
pub(crate) fn failure(error: RunError) -> anyhow::Error {
    match error {
        error if error.is_cancelled() => Failure::interrupted().into(),
        RunError::Process(error) => error.into(),
        error => error.into(),
    }
}

/// How a command ended, when that is worth a line: `None` for success and
/// for a Ctrl-C, which the user pressed themselves.
pub(crate) fn ending(exit: Exit, limit: Option<Duration>) -> Option<String> {
    if exit.timed_out {
        let limit = limit.map_or_else(String::new, |limit| format!(" of {}s", limit.as_secs()));
        return Some(format!(
            "stopped at the time limit{limit}; `gpterminal config set command_timeout <seconds>` changes it"
        ));
    }
    match (exit.code, exit.signal) {
        (Some(0), _) | (None, Some(INTERRUPT)) => None,
        (Some(code), _) => Some(format!("exit status {code}")),
        (None, Some(signal)) => Some(format!("ended by signal {signal}")),
        (None, None) => Some("ended without an exit status".to_owned()),
    }
}

/// The status this process exits with after running a command: the
/// command's own, as a shell would report it.
pub(crate) fn exit_code(exit: Exit) -> ExitCode {
    match u8::try_from(exit.shell_code()) {
        Ok(code) => ExitCode::from(code),
        // A Windows status outside 0..=255 is a failure all the same.
        Err(_) => ExitCode::from(exit::FAILURE),
    }
}

/// What went wrong with the user's hooks during a run. A hook cannot stop a
/// command; its failure is said once the command is done, so it never lands
/// in the middle of the command's own output.
#[derive(Debug, Clone, Default)]
struct HookFailures(Arc<Mutex<Vec<String>>>);

impl HookFailures {
    fn sink(&self) -> impl FnMut(RunEvent<'_>) + Send + 'static {
        let failures = self.clone();
        move |event| {
            if let RunEvent::Hook(report) = event {
                failures.note(report.failure());
            }
        }
    }

    fn note(&self, failure: Option<String>) {
        if let Some(failure) = failure {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(failure);
        }
    }

    fn show(&self, term: &Term) {
        let failures = std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner));
        for failure in failures {
            // A line that cannot be printed changes nothing about the run.
            let _ = term.err().show(&Status::caution(failure));
        }
    }
}

/// The output of a captured command on its way to the terminal, byte for
/// byte: it is the user's own command output, in their own terminal.
#[derive(Clone)]
struct LiveOutput {
    term: Term,
    stream: Live,
    last: Arc<Mutex<Option<u8>>>,
}

impl LiveOutput {
    fn new(term: Term, stream: Live) -> LiveOutput {
        LiveOutput {
            term,
            stream,
            last: Arc::default(),
        }
    }

    fn write(&self, bytes: &[u8]) {
        let Some(&last) = bytes.last() else {
            return;
        };
        self.raw(bytes);
        *self.last.lock().unwrap_or_else(PoisonError::into_inner) = Some(last);
    }

    /// Ends a last line the command left open, so that what is printed next
    /// starts on a line of its own.
    fn end_line(&self) {
        let last = *self.last.lock().unwrap_or_else(PoisonError::into_inner);
        if last.is_some_and(|byte| byte != b'\n') {
            self.raw(b"\n");
        }
    }

    fn raw(&self, bytes: &[u8]) {
        let printer = match self.stream {
            Live::Out => self.term.out(),
            Live::Err => self.term.err(),
            Live::Hidden => return,
        };
        // A reader that went away (`| head`) ends the output, not the run.
        let _ = printer.raw_bytes(bytes);
    }
}
