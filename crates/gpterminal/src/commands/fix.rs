//! `gpterminal fix`: a repaired version of the last command that failed.
//!
//! The command and its exit status come from the shell integration, which
//! sets [`LAST_COMMAND_VAR`] and [`LAST_STATUS_VAR`] for the `fuck`
//! function it defines. Without them the newest entry of the shell's
//! history file stands in, and `fix` says so, because that entry need not
//! be the command that failed.
//!
//! 3.x ran the last command a second time, unasked, to capture its error.
//! Here it runs again only when the user agrees or passed `--rerun`, only
//! when the local policy lets it, without a terminal and under the time
//! limit. The repaired command is a model's text: it is classified, shown
//! and confirmed like any other, and runs on the terminal.

use std::path::PathBuf;
use std::process::ExitCode;

use gpterminal_ai::Client;
use gpterminal_ai::assist::{self, FailedCommand, Host};
use gpterminal_core::error::exit;
use gpterminal_core::history::{self, HistoryError};
use gpterminal_core::integration::is_own_command;
use gpterminal_core::system::{UNKNOWN_SHELL, user_shell};
use gpterminal_core::{Env, Paths};
use gpterminal_exec::{Authorized, Consent, Decision};
use gpterminal_ui::components::{Choice, ChoicePrompt, CommandCard, Spinner, Status};

use super::init::{LAST_COMMAND_VAR, LAST_STATUS_VAR};
use super::run::executor::{self, Executor, Live};
use super::run::review::{self, Reviewed};
use super::run::{QUICK_DEADLINE, usable};
use crate::cli::fix::FixArgs;
use crate::context::Ctx;

#[cfg(test)]
mod tests;

pub async fn run(ctx: &Ctx, args: &FixArgs) -> anyhow::Result<ExitCode> {
    let env = ctx.env.as_ref();
    let last = match last_command(&ctx.paths, env, || user_shell(env))? {
        Found::Failed(last) => last,
        Found::NothingToRepair(why) => {
            ctx.term.err().show(&Status::info(why))?;
            return Ok(ExitCode::SUCCESS);
        }
    };
    let client = ctx.client()?.with_deadline(QUICK_DEADLINE);
    let typed_in = &ctx.system().await.shell;
    repair_and_run(ctx, &client, &Executor::new(ctx), last, typed_in, args).await
}

/// Where the last command was learned from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Source {
    /// The shell integration handed it over.
    Integration,
    /// The integration reported a failure without its command line (bash,
    /// for a command that added no history entry): the newest entry of the
    /// history file is assumed to be it.
    AssumedFromHistory(PathBuf),
    /// No integration is loaded: the newest entry of the history file.
    History { file: PathBuf, shell: &'static str },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LastCommand {
    pub(crate) command: String,
    /// `None` when only a history file was read, which records the line and
    /// not how it ended.
    pub(crate) exit_status: Option<i32>,
    pub(crate) source: Source,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Found {
    Failed(LastCommand),
    /// The integration says there is no failure to repair; this is why.
    NothingToRepair(String),
}

/// The command to repair: what the shell integration passed, and the
/// history file for whatever it did not. `typed_in` names the shell whose
/// history that is; it is asked only when the file has to be read, because
/// finding the shell out costs a process.
pub(crate) fn last_command(
    paths: &Paths,
    env: &dyn Env,
    typed_in: impl FnOnce() -> String,
) -> Result<Found, HistoryError> {
    let exit_status = env
        .get(LAST_STATUS_VAR)
        .and_then(|status| status.trim().parse::<i32>().ok());
    let handed_over = env
        .get(LAST_COMMAND_VAR)
        .map(|command| command.trim().to_owned())
        .filter(|command| !command.is_empty());
    if exit_status == Some(0) {
        return Ok(Found::NothingToRepair(
            "the last command succeeded; there is nothing to repair".to_owned(),
        ));
    }
    if let Some(command) = handed_over {
        if is_own_command(&command) {
            return Ok(Found::NothingToRepair(
                "the last command was GPTerminal's own; there is nothing to repair".to_owned(),
            ));
        }
        return Ok(Found::Failed(LastCommand {
            command,
            exit_status,
            source: Source::Integration,
        }));
    }
    let entry = history::last_command_of(&typed_in(), paths, env)?;
    Ok(Found::Failed(LastCommand {
        command: entry.command,
        exit_status,
        source: match exit_status {
            Some(_) => Source::AssumedFromHistory(entry.file),
            None => Source::History {
                file: entry.file,
                shell: entry.shell.name(),
            },
        },
    }))
}

impl LastCommand {
    /// The line that says which command is being repaired and how sure
    /// that is.
    fn introduction(&self) -> Status {
        let status = match self.exit_status {
            Some(status) => format!("exit status {status}"),
            None => "exit status not known".to_owned(),
        };
        match &self.source {
            Source::Integration => Status::info(format!("last command, {status}")),
            Source::AssumedFromHistory(file) => Status::caution(format!(
                "the shell did not record which command failed ({status}); assuming the last one in {}",
                file.display()
            )),
            Source::History { file, shell } => Status::info(format!(
                "last command taken from {} ({status}); `gpterminal init {shell}` in the shell's \
                 startup file hands over the command that failed",
                file.display()
            )),
        }
    }
}

/// What running the failed command again showed.
enum Rerun {
    /// It was not run again.
    Skipped,
    Failed {
        output: String,
        exit_status: i32,
    },
    Succeeded,
    Interrupted,
}

/// Repairs `last`, a line typed in the shell named `typed_in`.
pub(crate) async fn repair_and_run(
    ctx: &Ctx,
    client: &Client,
    executor: &Executor,
    last: LastCommand,
    typed_in: &str,
    args: &FixArgs,
) -> anyhow::Result<ExitCode> {
    let err = ctx.term.err();
    err.show(&last.introduction())?;
    let (output, exit_status) = match run_again(ctx, executor, &last, typed_in, args).await? {
        Rerun::Skipped => (None, last.exit_status),
        Rerun::Failed {
            output,
            exit_status,
        } => (Some(output), Some(exit_status)),
        Rerun::Succeeded => {
            err.show(&Status::info(
                "it succeeded this time; there is nothing to repair",
            ))?;
            return Ok(ExitCode::SUCCESS);
        }
        Rerun::Interrupted => return Ok(ExitCode::from(exit::INTERRUPTED)),
    };

    let host = Host {
        system: ctx.system().await,
        interpreter: executor.interpreter(),
    };
    let spinner = Spinner::start(&ctx.term, "working out a repair");
    let repaired = assist::repair(
        client,
        &host,
        &FailedCommand {
            command: &last.command,
            exit_status,
            output: output.as_deref(),
            request: None,
        },
        &ctx.interrupts.token(),
    )
    .await;
    drop(spinner);
    let Some(repaired) = usable(ctx, repaired?, "no repair found")? else {
        return Ok(ExitCode::from(exit::FAILURE));
    };

    if let Some(builtin) = shell_state_command(&repaired.command) {
        // A child process cannot change the directory, the variables or the
        // aliases of the shell the user sits in.
        if !repaired.explanation.is_empty() {
            err.line(format!("  {}", repaired.explanation))?;
        }
        err.show(&review::card(&executor.classify(&repaired.command)))?;
        err.show(&Status::info(format!(
            "not run: `{builtin}` changes the shell itself, so it has to be typed at your prompt"
        )))?;
        return Ok(ExitCode::SUCCESS);
    }

    let command = match review::review(ctx, executor, client, &host, &repaired, args.yes).await? {
        Reviewed::Run(command) => command,
        stopped => return Ok(stopped.exit_code_without_run()),
    };
    let exit = executor
        .attended(ctx, &command, None)
        .await
        .map_err(executor::failure)?;
    if let Some(ending) = executor::ending(exit, None) {
        err.show(&Status::failure(ending))?;
    }
    Ok(executor::exit_code(exit))
}

/// Shows the failed command and, when that is allowed and agreed to, runs
/// it once more for its error text.
async fn run_again(
    ctx: &Ctx,
    executor: &Executor,
    last: &LastCommand,
    typed_in: &str,
    args: &FixArgs,
) -> anyhow::Result<Rerun> {
    let err = ctx.term.err();
    // The line was written for the shell it was typed in. Under another
    // interpreter it could fail for a reason of its own, or do something
    // else altogether.
    if !same_shell(typed_in, executor.interpreter()) {
        err.show(&CommandCard::new(last.command.as_str()))?;
        if args.rerun {
            let interpreter = executor.interpreter();
            err.show(&Status::caution(if typed_in == UNKNOWN_SHELL {
                format!(
                    "not run again: the shell it was typed in is not known, and commands are \
                     run here with {interpreter}"
                )
            } else {
                format!(
                    "not run again: it was typed in {typed_in}, and commands are run here with \
                     {interpreter}"
                )
            }))?;
        }
        return Ok(Rerun::Skipped);
    }

    let verdict = executor.classify(&last.command);
    err.show(&review::card(&verdict))?;
    let consent = match verdict.decision() {
        Decision::Denied => {
            if args.rerun {
                err.show(&Status::caution(
                    "not run again: the safety policy blocks this command",
                ))?;
            }
            return Ok(Rerun::Skipped);
        }
        Decision::Allowed if args.rerun => Consent::Flag,
        // `--yes` is about the repaired command and asks for a run without
        // questions; this one is not answered by it.
        _ if args.yes || !ctx.term.can_prompt() => {
            if args.rerun {
                // Only a command the policy wants confirmed gets here.
                err.show(&Status::caution(if args.yes {
                    "not run again: it needs confirmation, and `--yes` answers only for the repair"
                } else {
                    "not run again: it needs confirmation and nobody can be asked"
                }))?;
            }
            return Ok(Rerun::Skipped);
        }
        _ => {
            let mut question = ChoicePrompt::new("Run it again to see the error?");
            if verdict.is_read_only() {
                question = question.default_yes();
            }
            let answer = review::ask(ctx, question).await?;
            if answer.is_interrupt() {
                return Ok(Rerun::Interrupted);
            }
            if answer.choice != Choice::Yes {
                return Ok(Rerun::Skipped);
            }
            Consent::User
        }
    };
    // The line is the user's own, yet it reaches the runner the way a
    // model's does: only with the policy's consent.
    let command: Authorized = verdict.authorize(consent)?;
    let spinner = Spinner::start(&ctx.term, "running it again");
    let finished = executor.captured(ctx, &command, None, Live::Hidden).await;
    drop(spinner);
    let finished = finished.map_err(executor::failure)?;
    Ok(
        match executor::ending(finished.exit, executor.time_limit()) {
            None if finished.success() => Rerun::Succeeded,
            // Ended by Ctrl-C.
            None => Rerun::Interrupted,
            Some(ending) => {
                err.show(&Status::info(format!("ran it again: {ending}")))?;
                Rerun::Failed {
                    output: finished.output,
                    exit_status: finished.exit.shell_code(),
                }
            }
        },
    )
}

/// Whether a line typed in `shell` means the same to `interpreter`.
fn same_shell(shell: &str, interpreter: &str) -> bool {
    const POWERSHELL: [&str; 2] = ["pwsh", "powershell"];
    shell == interpreter || (POWERSHELL.contains(&shell) && POWERSHELL.contains(&interpreter))
}

/// The builtin `command` consists of, when all it does is change the state
/// of the shell that runs it.
fn shell_state_command(command: &str) -> Option<&str> {
    const BUILTINS: [&str; 11] = [
        "cd", "pushd", "popd", "export", "unset", "alias", "unalias", "source", ".", "setopt",
        "unsetopt",
    ];
    // Anything chained after it would still do its work in a child.
    if command.contains([';', '&', '|', '\n', '(', '`']) {
        return None;
    }
    let first = command.split_whitespace().next()?;
    BUILTINS.iter().copied().find(|builtin| *builtin == first)
}
