//! `gpterminal run <request>`: one command planned for a request, reviewed,
//! run, and corrected once if it fails.
//!
//! The command runs captured, so that a failure can be shown to the model
//! that writes the correction; its output still appears as it is printed.
//! The process exits with the status of the last command that ran.
//!
//! The steps before a command runs are the same wherever a model writes a
//! single command, and `vibe` and `fix` take them from here: [`proposal`]
//! asks for the command, [`review`](review::review) shows it with the local
//! policy's verdict and settles whether it runs, and the [`Executor`] runs
//! it.

use std::process::ExitCode;
use std::time::Duration;

use gpterminal_ai::Client;
use gpterminal_ai::assist::{self, Answer, FailedCommand, Host, Proposal};
use gpterminal_core::Failure;
use gpterminal_core::error::exit;
use gpterminal_exec::{Authorized, RunOutput};
use gpterminal_ui::components::{ChoicePrompt, Spinner, Status};

use crate::cli::run::RunArgs;
use crate::context::Ctx;

pub(crate) mod executor;
pub(crate) mod piped;
pub(crate) mod review;
// The bench hands every command of a test to `sh`: see `tests.rs`.
#[cfg(all(test, unix))]
pub(crate) mod testing;
#[cfg(test)]
mod tests;

use executor::{Executor, Live};
use review::Reviewed;

/// How long one question to the model may take in `run`, `vibe`, `fix` and
/// `risk`, a second asking after an unusable answer included.
pub(crate) const QUICK_DEADLINE: Duration = Duration::from_secs(90);

pub async fn run(ctx: &Ctx, args: &RunArgs) -> anyhow::Result<ExitCode> {
    let request = args.request();
    let request = request.trim();
    if request.is_empty() {
        return Err(Failure::usage("no request given")
            .with_hint(
                "say what the command should do: `gpterminal run \"list the largest files\"`",
            )
            .into());
    }
    let client = ctx.client()?.with_deadline(QUICK_DEADLINE);
    plan_and_run(ctx, &client, &Executor::new(ctx), request, args.yes).await
}

/// Has the model write the command for `request`. `None` when it knows
/// none; its reason has been shown.
pub(crate) async fn proposal(
    ctx: &Ctx,
    client: &Client,
    host: &Host<'_>,
    request: &str,
    attached: Option<&str>,
) -> anyhow::Result<Option<Proposal>> {
    let spinner = Spinner::start(&ctx.term, "writing a command");
    let answer = assist::generate(client, host, request, attached, &ctx.interrupts.token()).await;
    drop(spinner);
    usable(ctx, answer?, "no command for that")
}

/// The proposal in `answer`, or `None` after saying why there is none.
pub(crate) fn usable(ctx: &Ctx, answer: Answer, nothing: &str) -> anyhow::Result<Option<Proposal>> {
    match answer {
        Answer::Command(proposal) => Ok(Some(proposal)),
        Answer::NoCommand { reason } => {
            let said = if reason.is_empty() {
                nothing.to_owned()
            } else {
                format!("{nothing}: {reason}")
            };
            ctx.term.err().show(&Status::caution(said))?;
            Ok(None)
        }
    }
}

pub(crate) async fn plan_and_run(
    ctx: &Ctx,
    client: &Client,
    executor: &Executor,
    request: &str,
    yes: bool,
) -> anyhow::Result<ExitCode> {
    let host = Host {
        system: ctx.system().await,
        interpreter: executor.interpreter(),
    };
    let Some(planned) = proposal(ctx, client, &host, request, None).await? else {
        return Ok(ExitCode::from(exit::FAILURE));
    };
    let command = match review::review(ctx, executor, client, &host, &planned, yes).await? {
        Reviewed::Run(command) => command,
        stopped => return Ok(stopped.exit_code_without_run()),
    };
    let first = execute(ctx, executor, &command).await?;
    if first.success() {
        return Ok(ExitCode::SUCCESS);
    }
    let failed = executor::exit_code(first.exit);

    // Asking the model again is an offer, made because the command failed:
    // turning it down leaves the failure as the outcome.
    if !yes {
        let offer = ChoicePrompt::new("Ask for a corrected command?").default_yes();
        let answer = review::ask(ctx, offer).await?;
        if answer.is_interrupt() {
            return Ok(ExitCode::from(exit::INTERRUPTED));
        }
        if !answer.is_yes() {
            return Ok(failed);
        }
    }
    let spinner = Spinner::start(&ctx.term, "working out a correction");
    let corrected = assist::repair(
        client,
        &host,
        &FailedCommand {
            command: command.command(),
            exit_status: Some(first.exit.shell_code()),
            output: Some(&first.output),
            request: Some(request),
        },
        &ctx.interrupts.token(),
    )
    .await;
    drop(spinner);
    let Some(corrected) = usable(ctx, corrected?, "no correction found")? else {
        return Ok(failed);
    };
    match review::review(ctx, executor, client, &host, &corrected, yes).await? {
        Reviewed::Run(command) => {
            let second = execute(ctx, executor, &command).await?;
            Ok(executor::exit_code(second.exit))
        }
        Reviewed::Interrupted => Ok(ExitCode::from(exit::INTERRUPTED)),
        // Nothing else ran: the first command's failure stands.
        Reviewed::Declined | Reviewed::Blocked => Ok(failed),
    }
}

/// Runs `command` captured, shows its output as it arrives and says how it
/// ended when that was not well.
async fn execute(
    ctx: &Ctx,
    executor: &Executor,
    command: &Authorized,
) -> anyhow::Result<RunOutput> {
    let finished = executor
        .captured(ctx, command, None, Live::Out)
        .await
        .map_err(executor::failure)?;
    if let Some(ending) = executor::ending(finished.exit, executor.time_limit()) {
        ctx.term.err().show(&Status::failure(ending))?;
    }
    Ok(finished)
}
