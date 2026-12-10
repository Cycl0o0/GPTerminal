//! Showing a command a model proposed and asking whether to run it: the
//! step `run`, `vibe` and `fix` share.
//!
//! The card states what the local policy decided, at once and without a
//! model call. A blocked command is never offered. Enter runs a command the
//! policy allows and never one it wants confirmed; `--yes` answers for both.
//! `e` lets the user change the line, which is then classified again, and
//! `?` asks the model what the command does and what is at stake: an
//! opinion shown under the policy line, never in place of it.

use std::process::ExitCode;

use gpterminal_ai::assist::{self, Assessment, AssistError, Host, Proposal};
use gpterminal_ai::{AiError, Client};
use gpterminal_core::error::exit;
use gpterminal_exec::{Authorized, Consent, Decision, Verdict};
use gpterminal_ui::Dismissed;
use gpterminal_ui::components::{
    Answer, Choice, ChoicePrompt, CommandCard, Policy, Spinner, Status, TextInput,
};

use super::executor::Executor;
use crate::context::Ctx;

/// How the review of a proposed command ended.
#[derive(Debug)]
pub(crate) enum Reviewed {
    /// Run this line: the proposal, or what the user made of it.
    Run(Authorized),
    Declined,
    /// The policy denies the line. It was shown with the reasons.
    Blocked,
    /// Ctrl-C at a prompt.
    Interrupted,
}

impl Reviewed {
    /// The exit status when nothing is run. Declining is a failure of the
    /// command the user started, like a blocked line.
    pub(crate) fn exit_code_without_run(&self) -> ExitCode {
        match self {
            Reviewed::Interrupted => ExitCode::from(exit::INTERRUPTED),
            Reviewed::Run(_) | Reviewed::Declined | Reviewed::Blocked => {
                ExitCode::from(exit::FAILURE)
            }
        }
    }
}

/// The card for a classified line.
pub(crate) fn card(verdict: &Verdict) -> CommandCard {
    let policy = match verdict.decision() {
        Decision::Denied => Policy::Blocked,
        Decision::NeedsConfirm => Policy::NeedsConfirmation,
        Decision::Allowed if verdict.is_read_only() => Policy::ReadOnly,
        Decision::Allowed => Policy::Allowed,
    };
    CommandCard::new(verdict.command()).policy(policy, verdict.reasons().iter().cloned())
}

/// `shown` with the model's opinion under the policy line.
pub(crate) fn with_advisory(shown: CommandCard, opinion: &Assessment) -> CommandCard {
    shown.advisory(
        opinion.score,
        opinion.level().as_str(),
        opinion.summary.clone(),
    )
}

/// What is said under the card of a line the policy denies.
pub(crate) fn blocked() -> Status {
    Status::failure("not run: the safety policy blocks this command")
}

/// Asks on the terminal. The prompt blocks its thread until it is answered,
/// so it waits on one of its own.
pub(crate) async fn ask(ctx: &Ctx, prompt: ChoicePrompt) -> anyhow::Result<Answer> {
    let term = ctx.term.clone();
    Ok(tokio::task::spawn_blocking(move || prompt.ask(&term)).await?)
}

/// The model's opinion of `command`, for the `?` key. `None` when there is
/// none to show: the reason was said, and the question is asked again.
pub(crate) async fn opinion(
    ctx: &Ctx,
    client: &Client,
    host: &Host<'_>,
    command: &str,
) -> anyhow::Result<Option<Assessment>> {
    let spinner = Spinner::start(&ctx.term, "asking what it does");
    let assessed = assist::assess(client, host, command, &ctx.interrupts.token()).await;
    drop(spinner);
    match assessed {
        Ok(opinion) => Ok(Some(opinion)),
        Err(AssistError::Ai(AiError::Cancelled)) => Err(AiError::Cancelled.into()),
        Err(error) => {
            let said = format!("no explanation: {error}");
            ctx.term
                .err()
                .show(&Status::caution(ctx.redactor.redact(&said)))?;
            Ok(None)
        }
    }
}

/// Shows the proposed command with the policy's verdict and settles whether
/// it runs. With `yes` nothing is asked: every line the policy does not
/// deny runs.
pub(crate) async fn review(
    ctx: &Ctx,
    executor: &Executor,
    client: &Client,
    host: &Host<'_>,
    proposal: &Proposal,
    yes: bool,
) -> anyhow::Result<Reviewed> {
    let err = ctx.term.err();
    if !proposal.explanation.is_empty() {
        err.line(format!("  {}", proposal.explanation))?;
    }
    let mut command = proposal.command.clone();
    let mut advisory: Option<Assessment> = None;
    loop {
        let verdict = executor.classify(&command);
        let shown = match &advisory {
            Some(opinion) => with_advisory(card(&verdict), opinion),
            None => card(&verdict),
        };
        err.show(&shown)?;
        if verdict.is_denied() {
            err.show(&blocked())?;
            return Ok(Reviewed::Blocked);
        }
        if yes {
            if !verdict.is_allowed() {
                err.show(&Status::caution("running it because of `--yes`"))?;
            }
            return Ok(Reviewed::Run(verdict.authorize(Consent::Flag)?));
        }

        let mut prompt = ChoicePrompt::new("Run it?").option(Choice::Edit);
        if advisory.is_none() {
            prompt = prompt.option(Choice::Explain);
        }
        if verdict.is_allowed() {
            prompt = prompt.default_yes();
        }
        let answer = ask(ctx, prompt).await?;
        match answer.choice {
            Choice::Yes => return Ok(Reviewed::Run(verdict.authorize(Consent::User)?)),
            Choice::Edit => match edited(ctx, &command).await? {
                Edit::Line(line) => {
                    command = line;
                    advisory = None;
                }
                Edit::Unchanged => {}
                Edit::Interrupted => return Ok(Reviewed::Interrupted),
            },
            Choice::Explain => advisory = opinion(ctx, client, host, &command).await?,
            _ if answer.is_interrupt() => return Ok(Reviewed::Interrupted),
            _ => return Ok(Reviewed::Declined),
        }
    }
}

enum Edit {
    Line(String),
    /// Nothing usable was entered; the line stays as it was.
    Unchanged,
    Interrupted,
}

/// Lets the user change `command` on a line of their own.
async fn edited(ctx: &Ctx, command: &str) -> anyhow::Result<Edit> {
    let term = ctx.term.clone();
    let input = TextInput::new("command").initial(command);
    let entered = tokio::task::spawn_blocking(move || input.read(&term)).await?;
    let err = ctx.term.err();
    Ok(match entered {
        Ok(line) if line.trim().is_empty() => {
            err.show(&Status::caution("an empty command cannot be run"))?;
            Edit::Unchanged
        }
        Ok(line) => Edit::Line(line.trim().to_owned()),
        Err(Dismissed::Interrupted) => Edit::Interrupted,
        Err(Dismissed::DumbTerminal) => {
            err.show(&Status::caution("this terminal cannot edit a line"))?;
            Edit::Unchanged
        }
        Err(Dismissed::Escaped | Dismissed::EndOfInput | Dismissed::NoTerminal) => Edit::Unchanged,
    })
}
