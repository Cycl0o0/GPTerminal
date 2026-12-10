//! `gpterminal suggest <buffer>`: the command line as typed so far,
//! completed or corrected.
//!
//! The Ctrl+G binding of `gpterminal init` puts whatever this prints back
//! into the edit buffer, so standard output carries the finished line and
//! nothing else, ever: nothing for an empty buffer, nothing when the call
//! fails, nothing when the line would hold a mask in place of a secret the
//! user typed, and nothing when the policy blocks the line: the binding
//! would leave it in the buffer, ready to run, with no mark on it. Nothing
//! is run and nothing is asked.

use std::process::ExitCode;
use std::time::Duration;

use gpterminal_ai::Client;
use gpterminal_ai::assist::{self, Host};
use gpterminal_core::Failure;
use gpterminal_core::system::UNKNOWN_SHELL;
use gpterminal_exec::{Dialect, Interpreter, Policy};
use gpterminal_ui::components::Spinner;

use crate::cli::suggest::SuggestArgs;
use crate::context::Ctx;

/// The line editor waits for the answer: past this, no answer is better.
const DEADLINE: Duration = Duration::from_secs(20);

pub async fn run(ctx: &Ctx, args: &SuggestArgs) -> anyhow::Result<ExitCode> {
    let buffer = args.buffer();
    if buffer.trim().is_empty() {
        return Ok(ExitCode::SUCCESS);
    }
    let client = ctx.client()?.with_deadline(DEADLINE);
    let typed_in = &ctx.system().await.shell;
    let line = finished_line(ctx, &client, typed_in, &buffer).await?;
    ctx.term.out().line(line)?;
    Ok(ExitCode::SUCCESS)
}

/// Fails for a line the policy of `shell`'s grammar denies.
fn allowed(shell: &str, line: &str) -> Result<(), Failure> {
    let verdict = Policy::new(Dialect::of_shell(shell)).classify(line);
    if !verdict.is_denied() {
        return Ok(());
    }
    Err(Failure::new(format!(
        "the suggested line is blocked by the policy: {}",
        verdict.reasons().join("; ")
    ))
    .with_hint("the line as typed is left as it was"))
}

/// `buffer` as the model would finish it, written for `typed_in`, the
/// shell it goes back to.
pub(crate) async fn finished_line(
    ctx: &Ctx,
    client: &Client,
    typed_in: &str,
    buffer: &str,
) -> anyhow::Result<String> {
    // The line is handed back to the user's own prompt, so it is their
    // shell that has to read it. Where that shell cannot be told, the one
    // that would run a command for them is the best guess.
    let fallback;
    let shell = if typed_in == UNKNOWN_SHELL {
        fallback = Interpreter::for_model(ctx.env.get("SHELL").as_deref());
        fallback.name()
    } else {
        typed_in
    };
    let host = Host {
        system: ctx.system().await,
        interpreter: shell,
    };
    let spinner = Spinner::start(&ctx.term, "completing the line");
    let line = assist::complete(client, &host, buffer, &ctx.interrupts.token()).await;
    drop(spinner);
    let line = line?;
    allowed(shell, &line)?;
    Ok(line)
}

// The bench these stand on is Unix-only: see `run/tests.rs`.
#[cfg(all(test, unix))]
mod tests;
