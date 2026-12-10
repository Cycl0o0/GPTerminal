//! `gpterminal gptdo <request>`: a request carried out as a sequence of
//! commands, each one classified by the local policy and approved before it
//! runs.
//!
//! The model proposes a small batch, the results go back to it, and it
//! proposes the next until it says the task is done. Who approves:
//!
//! - On a terminal the user is asked before each command. `a` stops the
//!   asking for commands the policy allows, for the rest of the run; a
//!   command the policy wants confirmed is always asked about (in 3.x `a`
//!   covered those too, and a resumed session kept doing so silently).
//! - `--yes` runs everything the policy does not deny.
//! - `--json` asks nothing: allowed commands run, the others need `--yes`.
//!   Standard output then carries one report and nothing else, whatever
//!   happens.
//!
//! Commands run captured, in a working directory that a lone `cd` moves.
//! With `--session` the run is saved after every command, so that a run
//! that is interrupted resumes from what really happened.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use gpterminal_ai::assist::Host;
use gpterminal_ai::{Client, Message, MessageRole};
use gpterminal_core::error::exit;
use gpterminal_core::redact::contains_mask;
use gpterminal_core::session::{GptDoRun, SessionData, SessionError};
use gpterminal_core::system::one_line;
use gpterminal_core::{Failure, Session, SessionKind, SessionStore};
use gpterminal_exec::{Authorized, Consent, ProcessError, RunError, Termination, Verdict};
use gpterminal_ui::Dismissed;
use gpterminal_ui::components::{Choice, ChoicePrompt, Heading, Reason, Spinner, Status};
use gpterminal_ui::style::Role;

use super::run::executor::{self, Executor, Live};
use super::run::{QUICK_DEADLINE, review};
use crate::cli::gptdo::GptdoArgs;
use crate::context::Ctx;

mod report;
mod step;
#[cfg(test)]
mod tests;

use report::{CommandReport, RunReport, StepReport};
use step::{Asking, Step, Stopped};

/// How many times the model is asked for a step in one invocation.
const MAX_STEPS: u32 = 100;

/// The name the usage record files a run under, also when `resume`
/// continues it.
const USAGE_NAME: &str = "gptdo";

pub async fn run(ctx: &Ctx, args: &GptdoArgs) -> anyhow::Result<ExitCode> {
    let request = args.request();
    let request = request.trim();
    if request.is_empty() {
        return Err(Failure::usage("no request given")
            .with_hint("say what to get done: `gpterminal gptdo \"set up a virtualenv\"`")
            .into());
    }
    let cwd = std::env::current_dir();
    let started_in = match &cwd {
        Ok(dir) => dir.to_string_lossy().into_owned(),
        Err(_) => String::new(),
    };
    let mut report = RunReport::new(request, &started_in);
    // A run that cannot start (no directory, no provider) still owes
    // `--json` its report.
    let ended = async {
        // 3.x went on with `.` here. The run tells the model where every
        // command ran and saves that place for `resume`, so it has to know
        // it.
        let cwd = cwd.map_err(|error| {
            Failure::new("cannot tell the working directory")
                .with_source(error)
                .with_hint("change to a directory that exists and start the run again")
        })?;
        let client = ctx.client()?;
        start(ctx, &client, args, request, cwd, &mut report).await
    }
    .await;
    if args.json {
        return conclude_report(ctx, report, ended);
    }
    ended.map(Ended::exit_code)
}

/// Continues the saved run in `session`. A finished run only says how it
/// ended.
pub async fn resume(ctx: &Ctx, session: Session<Message>) -> anyhow::Result<ExitCode> {
    ctx.usage.set_command(USAGE_NAME);
    match unfinished(ctx, &session)? {
        Some(saved) => resume_with(ctx, &ctx.client()?, session, saved).await,
        None => Ok(ExitCode::SUCCESS),
    }
}

/// The run saved in `session` when it can go on, or `None` for a run that
/// is finished, after saying how it ended. Checked before a client is
/// made: a finished run can be looked at without a provider.
fn unfinished(ctx: &Ctx, session: &Session<Message>) -> anyhow::Result<Option<GptDoRun<Message>>> {
    let name = &session.name;
    let SessionData::GptDo(saved) = &session.data else {
        return Err(Failure::new(format!("session \"{name}\" is not a gptdo session")).into());
    };
    if saved.completed {
        // Said every time, as `agent` says it: the summary alone would read
        // as if the run had just been done.
        let err = ctx.term.err();
        if saved.summary.trim().is_empty() {
            err.show(&Status::info(format!(
                "the run saved as {name} is complete; it left no summary"
            )))?;
        } else {
            err.show(&Status::info(format!(
                "the run saved as {name} is complete; its summary:"
            )))?;
            ctx.term.out().text(saved.summary.as_str())?;
        }
        return Ok(None);
    }
    if !Path::new(&saved.cwd).is_dir() {
        return Err(Failure::new(format!(
            "the directory this run was working in is gone: {}",
            saved.cwd
        ))
        .with_hint(format!(
            "bring the directory back, or drop the run with `gpterminal sessions delete {name}`"
        ))
        .into());
    }
    someone_to_ask(ctx)?;
    Ok(Some(saved.clone()))
}

async fn resume_with(
    ctx: &Ctx,
    client: &Client,
    session: Session<Message>,
    saved: GptDoRun<Message>,
) -> anyhow::Result<ExitCode> {
    let err = ctx.term.err();
    err.show(&Status::info(format!(
        "resuming {}: {}",
        session.name,
        one_line(&saved.request)
    )))?;
    if saved.auto_approve {
        err.show(&Status::info(
            "commands the policy allows run without asking, as chosen earlier in this run",
        ))?;
    }
    let mut messages = saved.messages;
    if messages
        .last()
        .is_some_and(|last| last.role == MessageRole::Assistant)
    {
        // A step that was planned and never reported on: a conversation
        // cannot go back to the model ending on the model's own turn.
        messages.push(Message::user(step::BATCH_INTERRUPTED.trim_start()));
    }
    let steps_done = messages
        .iter()
        .filter(|message| message.role == MessageRole::Assistant)
        .count();
    let mut report = RunReport::new(&saved.request, &saved.cwd);
    let mut run = Run {
        ctx,
        client,
        executor: &Executor::new(ctx),
        asking: Asking::User,
        always: saved.auto_approve,
        live: Live::Out,
        request: saved.request,
        messages,
        dirs: Dirs {
            current: PathBuf::from(saved.cwd),
            previous: None,
        },
        steps_done: u32::try_from(steps_done).unwrap_or(u32::MAX),
        saved: Some(Saved {
            store: SessionStore::new(&ctx.paths, ctx.clock.clone()),
            session,
        }),
        report: &mut report,
    };
    run.drive().await.map(Ended::exit_code)
}

/// How a run ended when no error ended it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ended {
    /// The model declared the task done.
    Completed,
    /// The user chose to stop.
    Quit,
    Interrupted,
}

impl Ended {
    fn exit_code(self) -> ExitCode {
        match self {
            Ended::Completed => ExitCode::SUCCESS,
            Ended::Quit => ExitCode::from(exit::FAILURE),
            Ended::Interrupted => ExitCode::from(exit::INTERRUPTED),
        }
    }
}

/// A run cannot ask without a terminal, and would otherwise pay for a plan
/// only to decline every command of it.
fn someone_to_ask(ctx: &Ctx) -> Result<(), Failure> {
    if ctx.term.can_prompt() {
        return Ok(());
    }
    Err(Failure::new("there is no terminal to approve commands on").with_hint(
        "pass `--yes` to run what the policy does not deny, or `--json` for a run that asks nothing",
    ))
}

async fn start(
    ctx: &Ctx,
    client: &Client,
    args: &GptdoArgs,
    request: &str,
    cwd: PathBuf,
    report: &mut RunReport,
) -> anyhow::Result<Ended> {
    let asking = match (args.yes, args.json) {
        (true, _) => Asking::NobodyYes,
        (false, true) => Asking::NobodyNo,
        (false, false) => Asking::User,
    };
    if asking == Asking::User {
        someone_to_ask(ctx)?;
    }
    let saved = match args.session.as_deref().map(str::trim) {
        Some(name) if !name.is_empty() => Some(Saved::open(ctx, name)?),
        _ => None,
    };
    let executor = Executor::new(ctx);
    let instructions = step::instructions(ctx.system().await, executor.interpreter(), asking);
    let mut run = Run {
        ctx,
        client,
        executor: &executor,
        asking,
        always: false,
        live: if args.json { Live::Err } else { Live::Out },
        request: request.to_owned(),
        messages: vec![Message::system(instructions), Message::user(request)],
        dirs: Dirs {
            current: cwd,
            previous: None,
        },
        steps_done: 0,
        saved,
        report,
    };
    run.drive().await
}

/// Prints the report of a `--json` run and settles the exit status: a
/// failure for a run that was aborted or in which a command failed.
fn conclude_report(
    ctx: &Ctx,
    mut report: RunReport,
    ended: anyhow::Result<Ended>,
) -> anyhow::Result<ExitCode> {
    match &ended {
        Ok(Ended::Completed) => {}
        Ok(Ended::Quit | Ended::Interrupted) => {
            report.aborted = true;
            report.error = Some("interrupted".to_owned());
        }
        Err(error) => {
            // A session that could not be saved after the last step leaves
            // a completed run with an error to report.
            report.aborted = !report.completed;
            report.error = Some(error.to_string());
        }
    }
    report.mask(&ctx.redactor);
    crate::json::print(&ctx.term.out(), &report)?;
    let ended = ended?;
    Ok(
        if ended == Ended::Completed && report.has_failed_command() {
            ExitCode::from(exit::FAILURE)
        } else {
            ended.exit_code()
        },
    )
}

/// The session a run is saved in.
struct Saved {
    store: SessionStore,
    session: Session<Message>,
}

impl Saved {
    /// The session for a new run under `name`. A name that holds a session
    /// of another kind, or a run that is not finished, is refused: 3.x
    /// replaced either without a word.
    fn open(ctx: &Ctx, name: &str) -> anyhow::Result<Saved> {
        let store = SessionStore::new(&ctx.paths, ctx.clock.clone());
        let fresh = SessionData::GptDo(GptDoRun {
            request: String::new(),
            messages: Vec::new(),
            cwd: String::new(),
            auto_approve: false,
            completed: false,
            summary: String::new(),
        });
        let session = match store.open::<Message>(name, SessionKind::GptDo)? {
            None => Session::new(name, fresh),
            Some(existing) => {
                if let SessionData::GptDo(run) = &existing.data
                    && !run.completed
                {
                    let name = &existing.name;
                    return Err(Failure::new(format!(
                        "session \"{name}\" holds a run that is not finished"
                    ))
                    .with_hint(format!(
                        "continue it with `gpterminal resume {name}`, or remove it with \
                         `gpterminal sessions delete {name}`"
                    ))
                    .into());
                }
                Session {
                    data: fresh,
                    ..existing
                }
            }
        };
        Ok(Saved { store, session })
    }
}

/// The working directory the commands of a run share.
struct Dirs {
    current: PathBuf,
    /// Where `cd -` leads.
    previous: Option<PathBuf>,
}

/// What became of a proposed command before it could run.
enum Approved {
    Run(Authorized),
    Declined,
    /// The policy wants a confirmation and nobody can be asked.
    Unconfirmed,
    Quit,
    Interrupted,
}

struct Run<'a> {
    ctx: &'a Ctx,
    client: &'a Client,
    executor: &'a Executor,
    asking: Asking,
    /// The user chose `a`: commands the policy allows run without asking.
    always: bool,
    live: Live,
    request: String,
    /// The conversation: instructions, request, then a step and the report
    /// on its batch in turn.
    messages: Vec<Message>,
    dirs: Dirs,
    /// Steps planned so far, those of earlier invocations included.
    steps_done: u32,
    saved: Option<Saved>,
    report: &'a mut RunReport,
}

impl Run<'_> {
    async fn drive(&mut self) -> anyhow::Result<Ended> {
        self.save(None, false)?;
        for _ in 0..MAX_STEPS {
            let number = self.steps_done + 1;
            let (step, reply) = self.plan(number).await?;
            self.steps_done = number;
            self.messages.push(Message::assistant(reply));

            let err = self.ctx.term.err();
            err.show(&Heading::new(format!("Step {number}")))?;
            if !step.message.is_empty() {
                err.line(format!("  {}", one_line(&step.message)))?;
            }
            if step.done {
                self.finish(&step.summary)?;
                return Ok(Ended::Completed);
            }
            if let Some(ended) = self.run_batch(number, &step).await? {
                return Ok(ended);
            }
        }
        let stopped = Failure::new(format!(
            "stopped after {MAX_STEPS} steps without completing the request"
        ));
        Err(match &self.saved {
            Some(saved) => stopped.with_hint(format!(
                "`gpterminal resume {}` continues from here",
                saved.session.name
            )),
            None => stopped,
        }
        .into())
    }

    /// Asks the model for the next step. An answer that cannot be read goes
    /// back to it once; 3.x gave the whole run up on the first one.
    async fn plan(&self, number: u32) -> anyhow::Result<(Step, String)> {
        let request = self.client.request(self.messages.clone());
        let spinner = Spinner::start(&self.ctx.term, format!("planning step {number}"));
        let planned = self
            .client
            .complete_checked(request, &self.ctx.interrupts.token(), step::read)
            .await;
        drop(spinner);
        planned?.map_err(|reason| {
            Failure::new(format!("the model's plan cannot be used: {reason}"))
                .with_hint("try again, or pass another model with `--model <id>`")
                .into()
        })
    }

    fn finish(&mut self, summary: &str) -> anyhow::Result<()> {
        self.report.completed = true;
        self.report.summary = summary.to_owned();
        let term = &self.ctx.term;
        if summary.is_empty() {
            term.err().show(&Status::success("done"))?;
        } else if self.live == Live::Out {
            term.out().text(summary)?;
        } else {
            term.err().text(summary)?;
        }
        self.save(None, true)?;
        Ok(())
    }

    /// Takes the commands of one step through approval and execution, in
    /// order, up to the first that does not succeed. `Some` ends the run.
    async fn run_batch(&mut self, number: u32, step: &Step) -> anyhow::Result<Option<Ended>> {
        let err = self.ctx.term.err();
        let total = step.commands.len();
        if total > 1 {
            for (index, proposed) in step.commands.iter().enumerate() {
                let listed = format!("  {}. {}", index + 1, one_line(&proposed.command));
                err.styled(Role::Dim, &listed)?;
            }
        }
        self.report.steps.push(StepReport {
            index: number,
            message: step.message.clone(),
            proposed_commands: step
                .commands
                .iter()
                .map(|proposed| proposed.command.clone())
                .collect(),
            commands: Vec::new(),
        });

        let mut feedback = String::new();
        let mut stopped = Stopped::No;
        let mut reached = 0;
        for proposed in &step.commands {
            reached += 1;
            let verdict = self.executor.classify(&proposed.command);
            err.show(&review::card(&verdict))?;
            if !proposed.rollback.is_empty() {
                err.styled(
                    Role::Dim,
                    &format!("  undo  {}", one_line(&proposed.rollback)),
                )?;
            }
            let mut record = CommandReport {
                command: proposed.command.clone(),
                decision: verdict.decision(),
                reasons: verdict.reasons().to_vec(),
                ran: false,
                exit_code: None,
                output: String::new(),
                error: None,
            };
            if verdict.is_denied() {
                err.show(&review::blocked())?;
                feedback.push_str(&step::denied(&proposed.command, &verdict.reason_line()));
                self.record(record);
                stopped = Stopped::NotAllowed;
                break;
            }
            if contains_mask(&proposed.command) && !contains_mask(&self.request) {
                err.show(&Status::failure(
                    "not run: the command holds the mask of a secret the model was never shown",
                ))?;
                feedback.push_str(&step::masked(&proposed.command));
                self.record(record);
                stopped = Stopped::NotAllowed;
                break;
            }
            let command = match self.approve(&verdict).await? {
                Approved::Run(command) => command,
                Approved::Declined => {
                    feedback.push_str(&step::declined(&proposed.command));
                    self.record(record);
                    stopped = Stopped::Refused;
                    break;
                }
                Approved::Unconfirmed => {
                    err.show(&Status::caution(
                        "not run: it needs confirmation and nobody can be asked; `--yes` allows it",
                    ))?;
                    feedback.push_str(&step::unconfirmed(
                        &proposed.command,
                        &verdict.reason_line(),
                    ));
                    self.record(record);
                    stopped = Stopped::NotAllowed;
                    break;
                }
                Approved::Quit => {
                    self.record(record);
                    return Ok(Some(Ended::Quit));
                }
                Approved::Interrupted => {
                    self.record(record);
                    return Ok(Some(Ended::Interrupted));
                }
            };

            if self.ctx.interrupts.token().is_cancelled() {
                // Stopped between the approval and the start: it did not run.
                self.record(record);
                return Ok(Some(Ended::Interrupted));
            }
            let before = self.dirs.current.clone();
            let ran = match self.execute(&command, &before).await {
                Ok(ran) => ran,
                Err(RunError::Cancelled { output, .. }) => {
                    // It was started and then stopped. What it did until
                    // then is done, so the report says that it ran, with
                    // the status a shell gives a command ended this way.
                    let stopped_by = self.ctx.interrupts.stopped_by();
                    let printed = self.ctx.redactor.redact(&output);
                    feedback.push_str(&step::interrupted(proposed, &before, &printed));
                    record.ran = true;
                    record.exit_code =
                        Some(stopped_by.unwrap_or(Termination::Interrupt).shell_code());
                    record.output = printed.into_owned();
                    record.error = Some("interrupted".to_owned());
                    self.record(record);
                    self.save(Some(&feedback), false)?;
                    return Ok(Some(Ended::Interrupted));
                }
                Err(error) if error.is_cancelled() => {
                    self.record(record);
                    return Ok(Some(Ended::Interrupted));
                }
                Err(error) => {
                    if let Some(reason) = unusable_directory(&error, &before) {
                        // Nothing starts in this directory, but a `cd` to
                        // another one needs no process: the model is told,
                        // and can lead the run out of it.
                        let said = format!(
                            "cannot start in the working directory {}: {reason}",
                            before.display()
                        );
                        err.show(&Status::failure(format!("not run: {said}")))?;
                        feedback.push_str(&step::no_directory(&proposed.command, &before, &reason));
                        record.error = Some(said);
                        self.record(record);
                        stopped = Stopped::Failed;
                        break;
                    }
                    // It never started: there is no exit status to report,
                    // and whatever kept it from starting (the interpreter)
                    // will keep the next one from starting.
                    record.error = Some(self.ctx.redactor.redact(&error.to_string()).into_owned());
                    self.record(record);
                    return Err(executor::failure(error));
                }
            };
            let printed = self.ctx.redactor.redact(&ran.output);
            feedback.push_str(&step::executed(&step::Ran {
                command: proposed,
                before: &before,
                after: &self.dirs.current,
                exit_code: ran.exit_code,
                output: &printed,
                timed_out: ran.timed_out.then(|| self.executor.time_limit()).flatten(),
            }));
            record.ran = true;
            record.exit_code = Some(ran.exit_code);
            record.output = printed.into_owned();
            self.record(record);
            self.save(Some(&feedback), false)?;
            if ran.exit_code != 0 {
                stopped = Stopped::Failed;
                break;
            }
        }

        let skipped = total - reached;
        if skipped > 0 {
            err.show(&Status::info(format!(
                "skipped the rest of this step: {skipped} more"
            )))?;
        }
        feedback.push_str(&step::closing(stopped, skipped));
        self.messages.push(Message::user(feedback));
        self.save(None, false)?;
        Ok(None)
    }

    /// Settles whether a command the policy does not deny runs.
    async fn approve(&mut self, verdict: &Verdict) -> anyhow::Result<Approved> {
        match self.asking {
            Asking::NobodyYes => return Ok(Approved::Run(verdict.authorize(Consent::Flag)?)),
            Asking::NobodyNo => {
                return Ok(match verdict.authorize(Consent::None) {
                    Ok(command) => Approved::Run(command),
                    Err(_) => Approved::Unconfirmed,
                });
            }
            Asking::User => {}
        }
        if self.always && verdict.is_allowed() {
            return Ok(Approved::Run(verdict.authorize(Consent::Flag)?));
        }
        let mut explained = false;
        loop {
            let mut prompt = ChoicePrompt::new("Run it?").option(Choice::Quit);
            if !explained {
                prompt = prompt.option(Choice::Explain);
            }
            if verdict.is_allowed() {
                prompt = prompt
                    .option_labelled(Choice::Always, "always, for allowed commands in this run")
                    .default_yes();
            }
            let answer = review::ask(self.ctx, prompt).await?;
            match answer.choice {
                Choice::Yes => return Ok(Approved::Run(verdict.authorize(Consent::User)?)),
                Choice::Always => {
                    self.always = true;
                    return Ok(Approved::Run(verdict.authorize(Consent::User)?));
                }
                Choice::Explain => {
                    let quick = self.client.clone().with_deadline(QUICK_DEADLINE);
                    let host = Host {
                        system: self.ctx.system().await,
                        interpreter: self.executor.interpreter(),
                    };
                    let opinion =
                        review::opinion(self.ctx, &quick, &host, verdict.command()).await?;
                    if let Some(opinion) = opinion {
                        explained = true;
                        let shown = review::with_advisory(review::card(verdict), &opinion);
                        self.ctx.term.err().show(&shown)?;
                    }
                }
                Choice::Quit => return Ok(Approved::Quit),
                _ if answer.is_interrupt() => return Ok(Approved::Interrupted),
                _ if matches!(
                    answer.reason,
                    Reason::Dismissed(Dismissed::NoTerminal | Dismissed::EndOfInput)
                ) =>
                {
                    // The terminal went away mid-run. Telling the model the
                    // user said no would have it plan on, unattended.
                    return Err(someone_to_ask(self.ctx)
                        .err()
                        .unwrap_or_else(|| Failure::new("the terminal stopped answering"))
                        .into());
                }
                _ => return Ok(Approved::Declined),
            }
        }
    }

    /// Runs an approved command in the run's working directory, which a
    /// lone `cd` changes.
    async fn execute(&mut self, command: &Authorized, before: &Path) -> Result<Ran, RunError> {
        let err = self.ctx.term.err();
        let home = self.ctx.paths.home_dir();
        let moved = self
            .executor
            .change_directory(
                self.ctx,
                command,
                before,
                home,
                self.dirs.previous.as_deref(),
            )
            .await?;
        let ran = match moved {
            Some(Ok(dir)) => {
                let _ = err.show(&Status::info(format!(
                    "working directory: {}",
                    dir.display()
                )));
                self.dirs.previous = Some(before.to_path_buf());
                self.dirs.current = dir;
                Ran {
                    exit_code: 0,
                    output: String::new(),
                    timed_out: false,
                }
            }
            Some(Err(refused)) => {
                let _ = err.show(&Status::failure(refused.to_string()));
                Ran {
                    exit_code: 1,
                    output: refused.to_string(),
                    timed_out: false,
                }
            }
            None => {
                let finished = self
                    .executor
                    .captured(self.ctx, command, Some(before), self.live)
                    .await?;
                if let Some(ending) = executor::ending(finished.exit, self.executor.time_limit()) {
                    let _ = err.show(&Status::failure(ending));
                }
                Ran {
                    exit_code: finished.exit.shell_code(),
                    output: finished.output,
                    timed_out: finished.exit.timed_out,
                }
            }
        };
        Ok(ran)
    }

    fn record(&mut self, command: CommandReport) {
        if let Some(step) = self.report.steps.last_mut() {
            step.commands.push(command);
        }
    }

    /// Writes the session, when the run has one. `pending` is the report on
    /// the commands of a batch that is still under way: it is saved as if
    /// the batch had been cut short there, which is what a resumed run
    /// finds if this one never gets further.
    fn save(&mut self, pending: Option<&str>, completed: bool) -> Result<(), SessionError> {
        let Some(saved) = &mut self.saved else {
            return Ok(());
        };
        let mut messages = self.messages.clone();
        if let Some(pending) = pending {
            messages.push(Message::user(format!(
                "{pending}{}",
                step::BATCH_INTERRUPTED
            )));
        }
        saved.session.data = SessionData::GptDo(GptDoRun {
            request: self.request.clone(),
            messages,
            cwd: self.dirs.current.to_string_lossy().into_owned(),
            auto_approve: self.always || self.asking == Asking::NobodyYes,
            completed,
            summary: self.report.summary.clone(),
        });
        saved.store.save(&mut saved.session)
    }
}

/// Why no process can be started in `dir`, when that is what `error` comes
/// down to: the directory was removed, or may not be entered.
fn unusable_directory(error: &RunError, dir: &Path) -> Option<String> {
    let RunError::Process(ProcessError::WorkingDir { .. } | ProcessError::Spawn { .. }) = error
    else {
        return None;
    };
    // Entering a directory and looking up `.` in it take the same
    // permission, and both fail for one that is gone.
    std::fs::metadata(dir.join("."))
        .err()
        .map(|reason| reason.to_string())
}

/// How an approved command ended.
struct Ran {
    exit_code: i32,
    output: String,
    timed_out: bool,
}
