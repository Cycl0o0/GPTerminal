//! `gpterminal vibe <description>`: a description turned into one command.
//!
//! On a terminal the command is shown with the local policy's verdict and
//! runs once the user agrees, on the terminal itself, as if they had typed
//! it. When standard output is not a terminal only the command is printed
//! (`cmd=$(gpterminal vibe ...)`), and so it is when nobody can be asked:
//! the end of a pipe is never consent. `--yes` prints the command and runs
//! it without asking, unless the policy denies it.
//!
//! Input piped in with a description is material for the command: the model
//! is shown a sample of it, and the command that runs reads all of it.

use std::process::ExitCode;

use gpterminal_ai::Client;
use gpterminal_ai::assist::Host;
use gpterminal_core::Failure;
use gpterminal_core::error::exit;
use gpterminal_exec::Consent;
use gpterminal_ui::components::Status;

use super::run::executor::{self, Executor};
use super::run::review::{self, Reviewed};
use super::run::{QUICK_DEADLINE, piped, proposal};
use crate::cli::vibe::VibeArgs;
use crate::context::Ctx;

pub async fn run(ctx: &Ctx, args: &VibeArgs) -> anyhow::Result<ExitCode> {
    let piped = piped::standard_input(ctx).await?;
    let described = Described::from(&args.description(), piped)?;
    let client = ctx.client()?.with_deadline(QUICK_DEADLINE);
    describe_and_run(ctx, &client, &Executor::new(ctx), described, args.yes).await
}

/// What the user asked for and what they piped in with it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Described {
    request: String,
    /// Becomes the standard input of the command.
    attached: Option<Vec<u8>>,
}

impl Described {
    /// Without a description the piped text is the description.
    pub(crate) fn from(description: &str, piped: Option<Vec<u8>>) -> Result<Described, Failure> {
        let description = description.trim();
        let piped = piped.filter(|bytes| !bytes.trim_ascii().is_empty());
        if !description.is_empty() {
            return Ok(Described {
                request: description.to_owned(),
                attached: piped,
            });
        }
        match piped {
            Some(bytes) => Ok(Described {
                request: String::from_utf8_lossy(&bytes).trim().to_owned(),
                attached: None,
            }),
            None => Err(Failure::usage("no description given").with_hint(
                "say what the command should do: `gpterminal vibe \"find files larger than 100 MB\"`",
            )),
        }
    }
}

pub(crate) async fn describe_and_run(
    ctx: &Ctx,
    client: &Client,
    executor: &Executor,
    described: Described,
    yes: bool,
) -> anyhow::Result<ExitCode> {
    let host = Host {
        system: ctx.system().await,
        interpreter: executor.interpreter(),
    };
    let sample = described.attached.as_deref().map(String::from_utf8_lossy);
    let written = proposal(ctx, client, &host, &described.request, sample.as_deref()).await?;
    let Some(written) = written else {
        return Ok(ExitCode::from(exit::FAILURE));
    };

    let (out, err) = (ctx.term.out(), ctx.term.err());
    let command = if yes {
        let verdict = executor.classify(&written.command);
        if verdict.is_denied() {
            err.show(&review::card(&verdict))?;
            err.show(&review::blocked())?;
            return Ok(ExitCode::from(exit::FAILURE));
        }
        if !verdict.is_allowed() {
            err.show(&Status::caution(format!(
                "needs confirmation ({}); running it because of `--yes`",
                verdict.reason_line()
            )))?;
        }
        out.line(written.command.as_str())?;
        verdict.authorize(Consent::Flag)?
    } else if !out.caps().tty || !ctx.term.can_prompt() {
        out.line(written.command.as_str())?;
        if out.caps().tty {
            err.show(&Status::info(
                "not run: there is no terminal to confirm on; pass `--yes` to run it",
            ))?;
        }
        return Ok(ExitCode::SUCCESS);
    } else {
        match review::review(ctx, executor, client, &host, &written, false).await? {
            Reviewed::Run(command) => command,
            stopped => return Ok(stopped.exit_code_without_run()),
        }
    };

    let exit = executor
        .attended(ctx, &command, described.attached)
        .await
        .map_err(executor::failure)?;
    if let Some(ending) = executor::ending(exit, None) {
        err.show(&Status::failure(ending))?;
    }
    Ok(executor::exit_code(exit))
}

#[cfg(test)]
mod tests;
