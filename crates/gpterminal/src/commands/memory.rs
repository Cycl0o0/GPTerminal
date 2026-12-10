//! `gpterminal memory`: the facts kept between conversations.
//!
//! The store of `gpterminal-core` enforces the limits and never overwrites a
//! file it cannot read; this is the command line around it. Two things
//! differ from 3.x on purpose: deleting a key that is not there fails
//! instead of printing `Not found` with status 0, and `clear` asks first.

use std::process::ExitCode;

use gpterminal_core::memory::{MAX_PROMPT_CHARS, MemoryEntry};
use gpterminal_core::suggest::closest;
use gpterminal_core::{Failure, MemoryStore};
use gpterminal_ui::components::{KeyValues, Status};
use gpterminal_ui::units;

use super::sessions::declined;
use crate::cli::memory::{MemoryArgs, MemoryCommand};
use crate::context::Ctx;

pub async fn run(ctx: &Ctx, args: &MemoryArgs) -> anyhow::Result<ExitCode> {
    let store = MemoryStore::new(&ctx.paths, ctx.clock.clone());
    match &args.command {
        None | Some(MemoryCommand::List) => list(ctx, &store),
        Some(MemoryCommand::Set(entry)) => set(ctx, &store, &entry.key, &entry.value()),
        Some(MemoryCommand::Delete(target)) => delete(ctx, &store, &target.key),
        Some(MemoryCommand::Clear(clear)) => self::clear(ctx, &store, clear.yes).await,
        Some(MemoryCommand::Search(search)) => self::search(ctx, &store, &search.query()),
    }
}

fn list(ctx: &Ctx, store: &MemoryStore) -> anyhow::Result<ExitCode> {
    let memory = store.load()?;
    let err = ctx.term.err();
    if memory.is_empty() {
        err.show(&Status::info(
            "nothing is remembered yet; `gpterminal memory set <key> <value>` adds a fact",
        ))?;
        return Ok(ExitCode::SUCCESS);
    }
    ctx.term.out().show(&rows(memory.entries()))?;
    // Entries 3.x stored without limits can be larger than what a prompt is
    // given; the user should know which of them the assistant never sees.
    let omitted = memory.prompt_block().omitted;
    if omitted > 0 {
        err.show(&Status::caution(format!(
            "{omitted} of {} do not fit into a prompt, which takes {MAX_PROMPT_CHARS} characters of memory; \
             the most recently changed entries are the ones passed on",
            counted(memory.entries().len()),
        )))?;
    }
    Ok(ExitCode::SUCCESS)
}

fn set(ctx: &Ctx, store: &MemoryStore, key: &str, value: &str) -> anyhow::Result<ExitCode> {
    let saved = store.set(key, value)?;
    ctx.term.out().show(&Status::success(format!(
        "saved {} = {}",
        saved.key, saved.value
    )))?;
    Ok(ExitCode::SUCCESS)
}

fn delete(ctx: &Ctx, store: &MemoryStore, key: &str) -> anyhow::Result<ExitCode> {
    match store.delete(key)? {
        Some(deleted) => {
            ctx.term
                .out()
                .show(&Status::success(format!("deleted {}", deleted.key)))?;
            Ok(ExitCode::SUCCESS)
        }
        None => {
            let memory = store.load()?;
            let keys = memory.entries().iter().map(|entry| entry.key.as_str());
            let hint = match closest(keys, key.trim()) {
                Some(near) => format!("did you mean `{near}`?"),
                None => "`gpterminal memory list` shows what is remembered".to_string(),
            };
            Err(
                Failure::new(format!("no memory with the key {:?}", key.trim()))
                    .with_hint(hint)
                    .into(),
            )
        }
    }
}

async fn clear(ctx: &Ctx, store: &MemoryStore, yes: bool) -> anyhow::Result<ExitCode> {
    let count = store.load()?.entries().len();
    if count == 0 {
        ctx.term
            .err()
            .show(&Status::info("nothing is remembered; nothing to delete"))?;
        return Ok(ExitCode::SUCCESS);
    }
    let question = if count == 1 {
        "Delete the one memory for good?".to_string()
    } else {
        format!("Delete all {} for good?", counted(count))
    };
    if !yes && let Some(status) = declined(ctx, question).await? {
        return Ok(status);
    }
    let deleted = store.clear()?;
    ctx.term
        .out()
        .show(&Status::success(format!("deleted {}", counted(deleted))))?;
    Ok(ExitCode::SUCCESS)
}

fn search(ctx: &Ctx, store: &MemoryStore, query: &str) -> anyhow::Result<ExitCode> {
    let memory = store.load()?;
    let found = memory.search(query);
    if found.is_empty() {
        ctx.term.err().show(&Status::info(format!(
            "no memory mentions {:?}",
            query.trim()
        )))?;
    } else {
        ctx.term.out().show(&rows(found))?;
    }
    Ok(ExitCode::SUCCESS)
}

/// Keys beside their values, in the order of the file.
fn rows<'e>(entries: impl IntoIterator<Item = &'e MemoryEntry>) -> KeyValues {
    let mut rows = KeyValues::new();
    for entry in entries {
        rows.entry(entry.key.clone(), entry.value.clone());
    }
    rows
}

fn counted(count: usize) -> String {
    units::counted(count, "memory", "memories")
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use crossterm::event::KeyCode;
    use gpterminal_core::MapEnv;
    use gpterminal_core::paths::CONFIG_DIR_VAR;
    use gpterminal_core::settings::Overrides;
    use gpterminal_ui::{Caps, Capture, ColorLevel};

    use super::*;
    use crate::cli::memory::{ClearArgs, DeleteArgs, SearchArgs, SetArgs};
    use crate::context::load_settings;
    use crate::interrupt::Interrupts;
    use crate::report::failure_of;

    fn ctx(home: &Path, capture: &Capture) -> Ctx {
        let env = MapEnv::new().with(CONFIG_DIR_VAR, home.to_string_lossy());
        let loaded = load_settings(&env, &Overrides::default()).expect("settings load");
        Ctx::new(
            loaded,
            Arc::new(env),
            capture.term().clone(),
            Interrupts::new(),
        )
    }

    fn at_a_terminal(keys: &[KeyCode]) -> Capture {
        let terminal = Caps::new(ColorLevel::None, true, Some(100), true);
        Capture::with_keys(terminal, terminal, keys.iter().copied())
    }

    async fn run_command(ctx: &Ctx, command: MemoryCommand) -> anyhow::Result<ExitCode> {
        run(
            ctx,
            &MemoryArgs {
                command: Some(command),
            },
        )
        .await
    }

    fn set_command(key: &str, value: &[&str]) -> MemoryCommand {
        MemoryCommand::Set(SetArgs {
            key: key.to_string(),
            value: value.iter().map(ToString::to_string).collect(),
        })
    }

    fn status(code: u8) -> String {
        format!("{:?}", ExitCode::from(code))
    }

    /// Fails the test unless the command ran and exited with status 0.
    #[track_caller]
    fn succeed(outcome: anyhow::Result<ExitCode>) {
        assert_eq!(
            format!("{:?}", outcome.expect("the command runs")),
            status(0)
        );
    }

    #[tokio::test]
    async fn what_is_set_is_listed_found_and_deleted_under_the_stored_key() {
        let home = tempfile::tempdir().expect("tempdir");
        let capture = Capture::plain();
        let ctx = ctx(home.path(), &capture);

        succeed(run_command(&ctx, set_command("  Editor ", &["I", "use", "neovim"])).await);
        succeed(run_command(&ctx, set_command("lang", &["rust"])).await);
        assert_eq!(
            capture.out(),
            "✓ saved Editor = I use neovim\n✓ saved lang = rust\n"
        );

        let listing = Capture::plain();
        succeed(
            run(
                &self::ctx(home.path(), &listing),
                &MemoryArgs { command: None },
            )
            .await,
        );
        assert_eq!(listing.out(), "Editor  I use neovim\nlang    rust\n");
        assert_eq!(listing.err(), "");

        let found = Capture::plain();
        let search = |query: &str| {
            MemoryCommand::Search(SearchArgs {
                query: vec![query.to_string()],
            })
        };
        let found_ctx = self::ctx(home.path(), &found);
        succeed(run_command(&found_ctx, search("NEOVIM")).await);
        succeed(run_command(&found_ctx, search("emacs")).await);
        assert_eq!(found.out(), "Editor  I use neovim\n");
        assert_eq!(found.err(), "· no memory mentions \"emacs\"\n");

        let deleted = Capture::plain();
        succeed(
            run_command(
                &self::ctx(home.path(), &deleted),
                MemoryCommand::Delete(DeleteArgs {
                    key: "editor".to_string(),
                }),
            )
            .await,
        );
        assert_eq!(deleted.out(), "✓ deleted Editor\n");
    }

    #[tokio::test]
    async fn an_empty_key_and_a_key_that_is_not_there_are_failures() {
        let home = tempfile::tempdir().expect("tempdir");
        let capture = Capture::plain();
        let ctx = ctx(home.path(), &capture);

        let empty = run_command(&ctx, set_command("  ", &["v"]))
            .await
            .expect_err("3.x printed `Saved:  = v` and stored nothing");
        assert_eq!(failure_of(empty).message(), "memory key cannot be empty");
        assert!(!home.path().join("memory.json").exists());

        succeed(run_command(&ctx, set_command("editor", &["helix"])).await);
        let delete = |key: &str| {
            MemoryCommand::Delete(DeleteArgs {
                key: key.to_string(),
            })
        };
        let near = failure_of(
            run_command(&ctx, delete("editr"))
                .await
                .expect_err("3.x exited 0 here"),
        );
        assert_eq!(near.message(), "no memory with the key \"editr\"");
        assert_eq!(near.hint(), Some("did you mean `editor`?"));
        assert_eq!(near.exit_code(), 1);
        let far = failure_of(run_command(&ctx, delete("zzz")).await.expect_err("missing"));
        assert_eq!(
            far.hint(),
            Some("`gpterminal memory list` shows what is remembered")
        );
    }

    #[tokio::test]
    async fn clear_asks_first_and_only_y_deletes() {
        let home = tempfile::tempdir().expect("tempdir");
        let quiet = Capture::plain();
        let seeded = ctx(home.path(), &quiet);
        for key in ["a", "b"] {
            succeed(run_command(&seeded, set_command(key, &["v"])).await);
        }
        let clear = |yes| MemoryCommand::Clear(ClearArgs { yes });
        let entries = || {
            MemoryStore::new(&seeded.paths, seeded.clock.clone())
                .load()
                .expect("load")
                .entries()
                .len()
        };

        // Enter is the default, which is no; so is any key that is not `y`.
        for key in [KeyCode::Enter, KeyCode::Char('x'), KeyCode::Esc] {
            let capture = at_a_terminal(&[key]);
            let exit = run_command(&ctx(home.path(), &capture), clear(false))
                .await
                .expect("declining is a status, not an error");
            assert_eq!(format!("{exit:?}"), status(1), "{key:?}");
            assert!(
                capture.err().contains("Delete all 2 memories for good?"),
                "{}",
                capture.err()
            );
            assert!(capture.err().contains("nothing was deleted"), "{key:?}");
            assert_eq!(entries(), 2, "{key:?}");
        }

        let no_terminal = Capture::plain();
        let exit = run_command(&ctx(home.path(), &no_terminal), clear(false))
            .await
            .expect("no terminal");
        assert_eq!(format!("{exit:?}"), status(1));
        assert!(
            no_terminal
                .err()
                .contains("pass `--yes` to delete without being asked"),
            "{}",
            no_terminal.err()
        );
        assert_eq!(entries(), 2);

        let agreed = at_a_terminal(&[KeyCode::Char('y')]);
        let exit = run_command(&ctx(home.path(), &agreed), clear(false))
            .await
            .expect("clear");
        assert_eq!(format!("{exit:?}"), status(0));
        assert_eq!(agreed.out(), "✓ deleted 2 memories\n");
        assert_eq!(entries(), 0);

        let nothing = Capture::plain();
        let exit = run_command(&ctx(home.path(), &nothing), clear(false))
            .await
            .expect("an empty store asks nothing");
        assert_eq!(format!("{exit:?}"), status(0));
        assert_eq!(
            nothing.err(),
            "· nothing is remembered; nothing to delete\n"
        );
    }

    #[tokio::test]
    async fn yes_clears_without_a_terminal_and_a_broken_file_is_left_alone() {
        let home = tempfile::tempdir().expect("tempdir");
        let capture = Capture::plain();
        let ctx = ctx(home.path(), &capture);
        succeed(run_command(&ctx, set_command("only", &["one"])).await);
        succeed(run_command(&ctx, MemoryCommand::Clear(ClearArgs { yes: true })).await);
        assert!(
            capture.out().ends_with("✓ deleted 1 memory\n"),
            "{}",
            capture.out()
        );
        assert_eq!(capture.err(), "");

        let file = home.path().join("memory.json");
        std::fs::write(&file, "{ not json").expect("write");
        for command in [
            MemoryCommand::Clear(ClearArgs { yes: true }),
            set_command("k", &["v"]),
            MemoryCommand::List,
        ] {
            let refused = failure_of(
                run_command(&ctx, command)
                    .await
                    .expect_err("3.x read a broken file as an empty store and replaced it"),
            );
            assert!(
                refused.message().contains("is not a valid memory file"),
                "{}",
                refused.message()
            );
        }
        assert_eq!(std::fs::read_to_string(&file).expect("read"), "{ not json");
    }

    #[tokio::test]
    async fn entries_too_large_for_a_prompt_are_pointed_out() {
        let home = tempfile::tempdir().expect("tempdir");
        // What 3.x could write: values without any limit. A prompt takes
        // each cut to 2,000 characters, and three of those at most.
        let big = "x".repeat(5_000);
        let entries: Vec<String> = (0..5)
            .map(|index| {
                format!(
                    r#"{{"key":"k{index}","value":"{big}","created_at":"2026-12-0{}T00:00:00Z"}}"#,
                    index + 1
                )
            })
            .collect();
        std::fs::write(
            home.path().join("memory.json"),
            format!(r#"{{"entries":[{}]}}"#, entries.join(",")),
        )
        .expect("write");
        let capture = Capture::plain();
        succeed(run_command(&ctx(home.path(), &capture), MemoryCommand::List).await);
        assert!(capture.out().starts_with("k0  xxxx"), "{}", capture.out());
        assert!(
            capture
                .err()
                .starts_with("! 2 of 5 memories do not fit into a prompt"),
            "{}",
            capture.err()
        );
    }
}
