//! `gpterminal agent`: an objective pursued with tools until the model
//! answers without calling one, within `--max-steps` model calls.
//!
//! With `--plan` the model first works out a plan in plan mode, where it
//! can look but change nothing, and the user approves it before anything
//! is done. A run is shown as one turn of the inline front end. Without a
//! terminal to ask on, the run stops at the first approval it needs,
//! unless `--yes` answers it.
//!
//! Exit status: 0 when the objective is done; 1 when the plan was
//! declined, the run stopped short of its objective (the step limit, an
//! answer cut off, an approval nobody could give, `q` at a prompt) or
//! failed; 130 when it was interrupted. A run saved under `--session` can
//! be taken up again with `gpterminal resume <name>`, and that is said
//! whenever it stops short; a new run may take the name of a finished one,
//! not of one that can still be taken up.

use std::process::ExitCode;
use std::sync::Arc;

use async_trait::async_trait;
use gpterminal_agent::approval::{AlwaysScope, Approval, ApprovalRequest, Approver};
use gpterminal_agent::engine::{Agent, AgentOptions, DEFAULT_MAX_STEPS, Mode};
use gpterminal_agent::events::{TurnEnd, TurnReport};
use gpterminal_ai::Message;
use gpterminal_core::error::exit;
use gpterminal_core::session::{Session, SessionData, SessionKind};
use gpterminal_core::system::one_line;
use gpterminal_core::{Failure, SessionStore};
use gpterminal_tui::slash::REMOTE_AGENT;
use gpterminal_ui::components::{Answer, Choice, ChoicePrompt, Reason, Status};
use gpterminal_ui::layout::{self, Breaks};
use gpterminal_ui::style::Role;
use ratatui::text::Span;
use serde::de::IgnoredAny;
use tokio_util::sync::CancellationToken;

use super::chat::interactive::notices;
use crate::cli::agent::AgentArgs;
use crate::context::Ctx;
use crate::conversation::{Options, Services};
use crate::inline::{Approvals, Inline, Stop, Unattended};
use crate::report;

#[cfg(test)]
mod tests;

/// The usage record's name for an agent run, also a resumed one.
const USAGE_NAME: &str = "agent";

/// What answers a run's questions when there is no terminal to ask on:
/// `agent` takes `--yes`, a resumed run does not.
const ON_A_TERMINAL_OR_WITH_YES: &str =
    "run it on a terminal, or give `--yes` to approve what the safety policy does not block";
const ON_A_TERMINAL: &str = "resume it on a terminal to answer what it asks";

pub async fn run(ctx: &Ctx, args: &AgentArgs) -> anyhow::Result<ExitCode> {
    let objective = args.objective();
    if objective.trim().is_empty() {
        return Err(Failure::usage("the objective is empty")
            .with_hint("say what to get done: `gpterminal agent \"add a --json flag to export\"`")
            .into());
    }
    let settings = match args.approval {
        Some(mode) => ctx.settings.with_approval_mode(mode),
        None => ctx.settings.clone(),
    };
    let sessions = SessionStore::new(&ctx.paths, ctx.clock.clone());
    if let Some(name) = &args.session {
        name_is_free(&sessions, name)?;
    }
    let inline = Inline::new(
        ctx,
        Approvals {
            yes: args.yes,
            unattended: Unattended::EndTurn,
        },
    )
    .listening();
    let services = Services::new(ctx, notices(ctx));
    let outcome = async {
        let setup = services
            .setup(ctx, Options::new(Mode::Agent, &settings), inline.approver())
            .await?;
        inline.explain_with(&setup);
        let options = AgentOptions {
            max_steps: args.max_steps,
            auto_approve: args.yes,
        };
        let mut agent = Agent::start(&objective, options, setup);
        if let Some(name) = &args.session {
            agent.engine_mut().name_session(name);
        }
        say_if_remote(ctx, &agent)?;
        let mut run = Run {
            ctx,
            inline: &inline,
            sessions: &sessions,
            unattended: ON_A_TERMINAL_OR_WITH_YES,
            agent,
        };
        if args.plan
            && let Some(declined) = run.plan(args.yes).await?
        {
            return Ok(declined);
        }
        run.carry_out().await
    }
    .await;
    services.shutdown().await;
    outcome
}

/// Refuses `name` for a new run when it holds an agent run that is not
/// finished: the new one would replace what that run did and could still
/// do. A finished run is replaced, as 3.x replaced every run and as gptdo
/// replaces a finished one; a session of another kind is refused by the
/// store.
fn name_is_free(sessions: &SessionStore, name: &str) -> anyhow::Result<()> {
    let Some(existing) = sessions.open::<IgnoredAny>(name, SessionKind::Agent)? else {
        return Ok(());
    };
    match &existing.data {
        SessionData::Agent(run) if !run.completed => {
            let name = &existing.name;
            Err(Failure::new(format!(
                "session \"{name}\" holds an agent run that is not finished"
            ))
            .with_hint(format!(
                "continue it with `gpterminal resume {name}`, remove it with `gpterminal sessions \
                 delete {name}`, or give this run another name"
            ))
            .into())
        }
        _ => Ok(()),
    }
}

/// Takes up a saved agent run where it stopped, in the directory it was
/// started in, with a fresh allowance of model calls.
pub(in crate::commands) async fn resume(
    ctx: &Ctx,
    session: Session<Message>,
) -> anyhow::Result<ExitCode> {
    ctx.usage.set_command(USAGE_NAME);
    let SessionData::Agent(saved) = &session.data else {
        return Err(
            Failure::new(format!("session \"{}\" is not an agent run", session.name)).into(),
        );
    };
    let err = ctx.term.err();
    if saved.completed {
        // Said every time: the summary alone would read as if the run had
        // just been done.
        if saved.summary.trim().is_empty() {
            err.show(&Status::info(format!(
                "the run saved as {} is complete; it left no summary",
                session.name
            )))?;
        } else {
            err.show(&Status::info(format!(
                "the run saved as {} is complete; its summary:",
                session.name
            )))?;
            ctx.term.out().text(saved.summary.as_str())?;
        }
        return Ok(ExitCode::SUCCESS);
    }
    err.show(&Status::info(format!(
        "resuming {}: {}",
        session.name,
        one_line(&saved.objective)
    )))?;
    if saved.auto_approve {
        err.show(&Status::info(
            "commands the policy allows run without asking, as chosen when the run was started",
        ))?;
    }
    let sessions = SessionStore::new(&ctx.paths, ctx.clock.clone());
    let inline = Inline::new(
        ctx,
        Approvals {
            yes: false,
            unattended: Unattended::EndTurn,
        },
    )
    .listening();
    let approver = resumed_approver(&inline, saved.auto_approve);
    let services = Services::new(ctx, notices(ctx));
    let outcome = async {
        let options = Options::new(Mode::Agent, &ctx.settings).resuming(&session);
        let setup = services.setup(ctx, options, approver).await?;
        inline.explain_with(&setup);
        let agent = Agent::resume(session, DEFAULT_MAX_STEPS, setup)?;
        say_if_remote(ctx, &agent)?;
        Run {
            ctx,
            inline: &inline,
            sessions: &sessions,
            unattended: ON_A_TERMINAL,
            agent,
        }
        .carry_out()
        .await
    }
    .await;
    services.shutdown().await;
    outcome
}

/// What answers the questions of a resumed run. A run whose saved
/// `auto_approve` is set (by `--yes`, or by 3.x after an `a` answer) has
/// the commands the policy allows run without asking, the scope "always"
/// has for commands, as gptdo resumes such a run. An "always" given during
/// a 4.0 run holds for that process only, so a resumed run asks again. `--yes` itself is not taken
/// up again: it also approves what the policy wants confirmed, and nobody
/// gave it to this command.
fn resumed_approver(inline: &Inline, auto_approve: bool) -> Arc<dyn Approver> {
    if auto_approve {
        Arc::new(AllowedCommandsRun {
            asking: inline.approver(),
        })
    } else {
        inline.approver()
    }
}

/// Approves the commands the policy allows and hands every other request
/// to `asking`, which a denied command never reaches.
struct AllowedCommandsRun {
    asking: Arc<dyn Approver>,
}

#[async_trait]
impl Approver for AllowedCommandsRun {
    async fn approve(&self, request: &ApprovalRequest, cancel: &CancellationToken) -> Approval {
        if request.always() == Some(AlwaysScope::AllowedCommands) {
            return Approval::Always;
        }
        self.asking.approve(request, cancel).await
    }
}

/// Says, once, that the provider runs an agent of its own, which the
/// approval mode does not hold.
fn say_if_remote(ctx: &Ctx, agent: &Agent) -> std::io::Result<()> {
    if agent.engine().runs_own_tools() {
        ctx.term.err().show(&Status::caution(REMOTE_AGENT))?;
    }
    Ok(())
}

/// One run on the terminal.
struct Run<'a> {
    ctx: &'a Ctx,
    inline: &'a Inline,
    sessions: &'a SessionStore,
    /// What is said when the run stopped because nobody could be asked.
    unattended: &'static str,
    agent: Agent,
}

impl Run<'_> {
    /// Has the model write its plan and asks whether to carry it out.
    /// `Some` is the status the command ends with: the plan was declined
    /// or never made.
    async fn plan(&mut self, yes: bool) -> anyhow::Result<Option<ExitCode>> {
        let report = self
            .inline
            .plan(&mut self.agent, &self.ctx.interrupts.token())
            .await;
        if !report.end.is_complete() {
            return self.stopped_short(report, false).map(Some);
        }
        if report.text.trim().is_empty() {
            return Err(Failure::new("the model wrote no plan")
                .with_hint("run it again, or without `--plan`")
                .into());
        }
        let question = ChoicePrompt::new("Carry out this plan?")
            .option(Choice::Yes)
            .option(Choice::No);
        let err = self.ctx.term.err();
        let approved = if yes {
            let look = err.look();
            let yes = Answer {
                choice: Choice::Yes,
                reason: Reason::Pressed,
            };
            let mut record = question.record(&yes, &look);
            record
                .spans
                .push(Span::styled(" (`--yes`)", look.style(Role::Dim)));
            err.text(layout::wrap_line(&record, look.width(), 2, Breaks::Words))?;
            true
        } else {
            let term = self.ctx.term.clone();
            let answer = tokio::task::spawn_blocking(move || question.ask(&term)).await?;
            if answer.is_interrupt() {
                return Err(Failure::interrupted().into());
            }
            answer.is_yes()
        };
        if !approved {
            err.show(&Status::info("nothing was carried out"))?;
            if !self.ctx.term.can_prompt() {
                err.show(&Status::info(
                    "there is no terminal to ask on; `--yes` approves the plan",
                ))?;
            }
            return Ok(Some(ExitCode::from(exit::FAILURE)));
        }
        self.agent.approve_plan();
        // The approved plan is part of the run from here on, also if the
        // run stops before its first step.
        if self.agent.engine().session_name().is_some() {
            self.agent.save(self.sessions)?;
        }
        Ok(None)
    }

    /// Runs the agent until it stops, saves the run when it has a name, and
    /// says how it ended.
    async fn carry_out(mut self) -> anyhow::Result<ExitCode> {
        let report = self
            .inline
            .run(&mut self.agent, &self.ctx.interrupts.token())
            .await;
        // Saved whatever happened, a failure too: the steps that were done
        // are part of the run.
        let saved = match self.agent.engine().session_name() {
            Some(_) => self.agent.save(self.sessions).map_err(Failure::from),
            None => Ok(()),
        };
        let status = if report.end.is_complete() {
            self.ctx.term.err().show(&Status::success(format!(
                "objective done after {}",
                steps(self.agent.step_count())
            )))?;
            Ok(ExitCode::SUCCESS)
        } else {
            self.stopped_short(report, saved.is_ok())
        };
        match (status, saved) {
            (status, Ok(())) => status,
            (Ok(_), Err(unsaved)) => Err(unsaved.into()),
            (status, Err(unsaved)) => {
                report::print(&self.ctx.term, &self.ctx.redactor, &unsaved);
                status
            }
        }
    }

    /// The status of a run that ended before its objective was done, after
    /// saying how to go on. `saved` says whether the run's file holds what
    /// it did.
    fn stopped_short(&self, report: TurnReport, saved: bool) -> anyhow::Result<ExitCode> {
        let err = self.ctx.term.err();
        let named = self.agent.engine().session_name().map(str::to_owned);
        let resumable = named.clone().filter(|_| saved);
        let status = match report.end {
            TurnEnd::Complete => return Ok(ExitCode::SUCCESS),
            TurnEnd::StepLimit { .. } => {
                // The agent crate's notice above this line names the
                // limit; how to go on depends on the run having a name.
                if named.is_none() {
                    err.show(&Status::info(
                        "this run has no session to resume: give it more with `--max-steps`, \
                         and a `--session <name>` to be able to continue a run that stops",
                    ))?;
                }
                Ok(ExitCode::from(exit::FAILURE))
            }
            TurnEnd::Stopped { .. } | TurnEnd::RoundCap { .. } => Ok(ExitCode::from(exit::FAILURE)),
            TurnEnd::EmptyMessage => Ok(ExitCode::from(exit::USAGE)),
            TurnEnd::Failed(error) => Err(anyhow::Error::from(error)),
            TurnEnd::Cancelled => match self.inline.stopped_by() {
                Some(Stop::Quit) => Ok(ExitCode::from(exit::FAILURE)),
                Some(Stop::NobodyToAsk) => {
                    err.show(&Status::info(self.unattended))?;
                    Ok(ExitCode::from(exit::FAILURE))
                }
                Some(Stop::Escape | Stop::Interrupt) => Ok(ExitCode::from(exit::INTERRUPTED)),
                // The command's own token: a signal, whose status the
                // process ends with.
                None => Err(Failure::interrupted().into()),
            },
        };
        if let Some(name) = resumable {
            err.show(&Status::info(format!(
                "continue it with `gpterminal resume {name}`"
            )))?;
        }
        status
    }
}

/// `1 step`, `4 steps`.
pub(in crate::commands) fn steps(count: u32) -> String {
    if count == 1 {
        "1 step".to_owned()
    } else {
        format!("{count} steps")
    }
}
