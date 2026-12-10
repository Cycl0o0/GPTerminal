//! `gpterminal sessions`: list, show, rename and delete saved sessions.
//!
//! The store of `gpterminal-core` owns the files; this is what the user is
//! shown of them. `abort` deletes through [`delete`] as well, so the two
//! commands 3.x gave different prompts, flags and wording ask one question.

use std::path::Path;
use std::process::ExitCode;

use gpterminal_core::error::exit;
use gpterminal_core::session::{Session, SessionError, SessionKind, normalize_name, stored_name};
use gpterminal_core::{Failure, SessionStore};
use gpterminal_ui::components::{ChoicePrompt, Status};
use serde::de::IgnoredAny;

use crate::cli::sessions::{RenameArgs, SessionsArgs, SessionsCommand};
use crate::context::Ctx;

mod list;
mod show;

pub async fn run(ctx: &Ctx, args: &SessionsArgs) -> anyhow::Result<ExitCode> {
    let store = SessionStore::new(&ctx.paths, ctx.clock.clone());
    match &args.command {
        None => list::run(ctx, &store, args.json),
        Some(SessionsCommand::List(list)) => list::run(ctx, &store, args.json || list.json),
        Some(SessionsCommand::Show(show)) => show::run(ctx, &store, show, args.json || show.json),
        Some(SessionsCommand::Rename(names)) => {
            reports_in_words(args, "rename")?;
            rename(ctx, &store, names)
        }
        Some(SessionsCommand::Delete(target)) => {
            reports_in_words(args, "delete")?;
            delete(ctx, &target.session, target.yes).await
        }
    }
}

/// `sessions --json rename` and `sessions --json delete` are refused. The
/// option stands before the subcommand, so the command line takes it; a
/// script that asked for JSON and got a sentence would parse nothing.
fn reports_in_words(args: &SessionsArgs, subcommand: &str) -> Result<(), Failure> {
    if !args.json {
        return Ok(());
    }
    Err(
        Failure::usage(format!("`sessions {subcommand}` has no JSON output")).with_hint(format!(
            "run `gpterminal sessions {subcommand}` without `--json`; the list and `show` have it"
        )),
    )
}

/// The names are echoed as they are stored: `my chat!!` is kept as
/// `my_chat`, and 3.x left the user to find that out.
fn rename(ctx: &Ctx, store: &SessionStore, names: &RenameArgs) -> anyhow::Result<ExitCode> {
    let old = stored_name(&names.old)?;
    let new = stored_name(&names.new)?;
    store.rename(&names.old, &names.new)?;
    let out = ctx.term.out();
    if old == new {
        out.show(&Status::info(format!(
            "session {old} already has that name"
        )))?;
    } else {
        out.show(&Status::success(format!("renamed session {old} to {new}")))?;
    }
    Ok(ExitCode::SUCCESS)
}

/// The file of session `name` as a JSON document, unknown members and all,
/// with the credentials it holds masked like every JSON output:
/// what `sessions show --json` and `resume --export` print. A file that is
/// no session is an error, as everywhere else, and not a document on
/// standard output.
pub(in crate::commands) fn masked_file(
    ctx: &Ctx,
    store: &SessionStore,
    name: &str,
) -> anyhow::Result<String> {
    let file = store.read_raw(name)?;
    let corrupt = |error: serde_json::Error| SessionError::Corrupt {
        name: normalize_name(name),
        reason: error.to_string(),
    };
    serde_json::from_str::<Session<IgnoredAny>>(&file).map_err(corrupt)?;
    let masked = ctx.redactor.redact(&file);
    // A mask that reached across the quoting of the file would leave text
    // that is no JSON: such a file is not printed at all.
    if serde_json::from_str::<Session<IgnoredAny>>(&masked).is_err() {
        return Err(Failure::new(format!(
            "session {} cannot be printed with its credentials masked",
            normalize_name(name)
        ))
        .with_hint("its file is in the sessions directory of the configuration")
        .into());
    }
    Ok(masked.into_owned())
}

/// What the name given to `sessions delete` or `abort` stands for.
enum Target {
    Session {
        stored: String,
        kind: SessionKind,
    },
    /// A file among the sessions that cannot be read as one, by its file
    /// name.
    Unreadable {
        file_name: String,
    },
}

/// Finds what `name` names: a session first, as everywhere else, then a
/// file the list reports as unreadable.
///
/// Every file the list complains about can be named here, because deleting
/// it is the way to end the complaint: one that does not parse, one this
/// user may not read, a link whose target is gone, and one whose file name
/// no session name maps to (`my chat.json`), which is found by that file
/// name with or without `.json`.
fn locate(sessions_dir: &Path, store: &SessionStore, name: &str) -> Result<Target, SessionError> {
    let stored = stored_name(name);
    if let Ok(stored) = &stored {
        let file_name = format!("{stored}.json");
        // Not `exists`: that follows a link and misses one that leads
        // nowhere.
        let is_there = sessions_dir
            .join(&file_name)
            .symlink_metadata()
            .is_ok_and(|file| !file.is_dir());
        if is_there {
            return Ok(match store.load::<IgnoredAny>(stored) {
                Ok(session) => Target::Session {
                    stored: stored.clone(),
                    kind: session.kind(),
                },
                Err(_) => Target::Unreadable { file_name },
            });
        }
    }
    let with_extension = format!("{name}.json");
    let unreadable = store
        .list()?
        .unreadable
        .into_iter()
        .find(|file| file.file_name == name || file.file_name == with_extension);
    match (unreadable, stored) {
        (Some(file), _) => Ok(Target::Unreadable {
            file_name: file.file_name,
        }),
        (None, Ok(stored)) => Err(SessionError::NotFound { name: stored }),
        (None, Err(unusable)) => Err(unusable),
    }
}

/// Deletes one session after asking, for `sessions delete` and `abort`.
///
/// What is to be deleted is looked up before anything is asked: 3.x's
/// `sessions delete` asked about a name first and found out afterwards that
/// nothing was stored under it.
pub(super) async fn delete(ctx: &Ctx, name: &str, yes: bool) -> anyhow::Result<ExitCode> {
    let store = SessionStore::new(&ctx.paths, ctx.clock.clone());
    let sessions_dir = ctx.paths.sessions_dir();
    let target = locate(&sessions_dir, &store, name)?;
    let (what, deleted) = match &target {
        Target::Session { stored, kind } => (
            format!("the {kind} session {stored}"),
            format!("deleted session {stored}"),
        ),
        Target::Unreadable { file_name } => (
            format!("the unreadable session file {file_name}"),
            format!("deleted the session file {file_name}"),
        ),
    };
    if !yes && let Some(status) = declined(ctx, format!("Delete {what} for good?")).await? {
        return Ok(status);
    }
    match &target {
        Target::Session { stored, .. } => store.delete(stored).map_err(|error| match error {
            SessionError::Io { source, .. } => {
                cannot_delete(&sessions_dir.join(format!("{stored}.json")), source)
            }
            other => Failure::from(other),
        })?,
        Target::Unreadable { file_name } => {
            let file = sessions_dir.join(file_name);
            std::fs::remove_file(&file).map_err(|error| cannot_delete(&file, error))?;
        }
    }
    ctx.term.out().show(&Status::success(deleted))?;
    Ok(ExitCode::SUCCESS)
}

/// A file is removed from its directory, so that is what has to allow it.
fn cannot_delete(file: &Path, error: std::io::Error) -> Failure {
    let failure = Failure::new(format!("cannot delete {}", file.display()));
    let failure = match (error.kind(), file.parent()) {
        (std::io::ErrorKind::PermissionDenied, Some(directory)) => failure.with_hint(format!(
            "deleting a file needs write access to its directory, {}",
            directory.display()
        )),
        _ => failure,
    };
    failure.with_source(error)
}

/// Asks before saved state is deleted for good. `None` is a yes; otherwise
/// the status to exit with, after a line that says nothing was deleted.
///
/// Only `y` deletes. Enter, any other key, end of input and a missing
/// terminal all leave things as they are, and that is a failure of the
/// command: the user asked for a deletion that did not happen.
pub(super) async fn declined(ctx: &Ctx, question: String) -> anyhow::Result<Option<ExitCode>> {
    let prompt = ChoicePrompt::new(question);
    let term = ctx.term.clone();
    let could_ask = term.can_prompt();
    let answer = tokio::task::spawn_blocking(move || prompt.ask(&term)).await?;
    if answer.is_yes() {
        return Ok(None);
    }
    if answer.is_interrupt() {
        return Ok(Some(ExitCode::from(exit::INTERRUPTED)));
    }
    let note = if could_ask {
        "nothing was deleted"
    } else {
        "nothing was deleted; pass `--yes` to delete without being asked"
    };
    ctx.term.err().show(&Status::info(note))?;
    Ok(Some(ExitCode::from(exit::FAILURE)))
}

#[cfg(test)]
mod tests;
