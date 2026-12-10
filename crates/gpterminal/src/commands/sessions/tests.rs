use std::path::Path;
use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use gpterminal_core::paths::CONFIG_DIR_VAR;
use gpterminal_core::settings::Overrides;
use gpterminal_core::system::Timestamp;
use gpterminal_core::{Clock, MapEnv, Paths};
use gpterminal_ui::{Caps, Capture, ColorLevel};

use super::*;
use crate::cli::sessions::{DeleteArgs, ListArgs, ShowArgs};
use crate::context::load_settings;
use crate::interrupt::Interrupts;
use crate::report::failure_of;

const KEY: &str = "sk-proj-SECRETabcdefghijklmnopqrstuvwxyz0123456789";

const CHAT: &str = r#"{"kind":"chat","name":"chat-one","updated_at":"2026-12-09T08:30:24.082036Z",
  "chat":{"transcript":[{"role":"user","content":"hello","timestamp":"09:30"},
                        {"role":"assistant","content":"hi\nthere","timestamp":"09:30"}],
          "history":[{"role":"user","content":"hello"}]},
  "kept_by_a_newer_version":{"a":1}}"#;
const GPTDO: &str = r#"{"kind":"gptdo","name":"plan-one","updated_at":"2026-12-08T17:02:00Z",
  "gptdo":{"request":"deploy the staging stack","messages":[{"role":"user"}],"cwd":"/srv","auto_approve":false,
           "completed":true,"summary":"done"}}"#;
const AGENT: &str = r#"{"kind":"agent","name":"nightly","updated_at":"2026-12-07T02:00:00Z",
  "agent":{"objective":"audit the dependency tree","messages":[],"cwd":"/work","auto_approve":true,
           "completed":false,"summary":"","step_count":1}}"#;

fn write_session(home: &Path, name: &str, json: &str) {
    let sessions = home.join("sessions");
    std::fs::create_dir_all(&sessions).expect("sessions directory");
    std::fs::write(sessions.join(format!("{name}.json")), json).expect("write session");
}

fn exists(home: &Path, name: &str) -> bool {
    home.join("sessions").join(format!("{name}.json")).exists()
}

fn ctx(home: &Path, capture: &Capture) -> Ctx {
    let env = MapEnv::new()
        .with(CONFIG_DIR_VAR, home.to_string_lossy())
        .with("OPENAI_API_KEY", KEY);
    let loaded = load_settings(&env, &Overrides::default()).expect("settings load");
    Ctx::new(
        loaded,
        Arc::new(env),
        capture.term().clone(),
        Interrupts::new(),
    )
}

fn at_a_terminal<K: Into<KeyEvent> + Copy>(keys: &[K]) -> Capture {
    let terminal = Caps::new(ColorLevel::None, true, Some(100), true);
    Capture::with_keys(terminal, terminal, keys.iter().copied())
}

fn command(command: SessionsCommand) -> SessionsArgs {
    SessionsArgs {
        json: false,
        command: Some(command),
    }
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

#[test]
fn the_table_lists_every_kind_with_what_it_holds() {
    let home = tempfile::tempdir().expect("tempdir");
    write_session(home.path(), "chat-one", CHAT);
    write_session(home.path(), "plan-one", GPTDO);
    write_session(home.path(), "nightly", AGENT);
    let clock = Clock::fixed(Timestamp::parse("2026-12-09T12:00:00Z").expect("timestamp"))
        .with_utc_offset(1);
    let listing = SessionStore::new(&Paths::at(home.path()), clock.clone())
        .list()
        .expect("list");

    let capture = Capture::plain();
    capture
        .term()
        .out()
        .show(&list::table(&listing.entries, &clock, "·"))
        .expect("print");
    assert_eq!(
        capture.out(),
        "name      kind   updated           detail\n\
         chat-one  chat   2026-12-09 09:30  2 messages · hi there\n\
         plan-one  gptdo  2026-12-08 18:02  completed · deploy the staging stack\n\
         nightly   agent  2026-12-07 03:00  in progress, 1 step · audit the dependency tree\n"
    );
}

#[tokio::test]
async fn files_that_are_no_sessions_are_named_beside_the_list() {
    let home = tempfile::tempdir().expect("tempdir");
    let empty = Capture::plain();
    succeed(
        run(
            &ctx(home.path(), &empty),
            &SessionsArgs {
                json: false,
                command: None,
            },
        )
        .await,
    );
    assert_eq!(empty.out(), "");
    assert_eq!(empty.err(), "· no saved sessions\n");

    write_session(home.path(), "plan-one", GPTDO);
    write_session(home.path(), "broken", "{ not json");
    let capture = Capture::plain();
    succeed(
        run(
            &ctx(home.path(), &capture),
            &command(SessionsCommand::List(ListArgs { json: false })),
        )
        .await,
    );
    assert!(
        capture.out().contains("plan-one  gptdo"),
        "{}",
        capture.out()
    );
    assert!(!capture.out().contains("broken"), "{}", capture.out());
    assert!(
        capture.err().starts_with("! cannot read broken.json: "),
        "{}",
        capture.err()
    );
}

#[tokio::test]
async fn the_json_list_has_the_serve_fields_and_masks_credentials() {
    let home = tempfile::tempdir().expect("tempdir");
    write_session(home.path(), "plan-one", GPTDO);
    write_session(home.path(), "nightly", AGENT);
    write_session(
        home.path(),
        "leaky",
        &format!(
            r#"{{"kind":"code","name":"leaky","chat":{{"transcript":[{{"role":"user","content":"my key is {KEY}"}}]}}}}"#
        ),
    );
    for args in [
        SessionsArgs {
            json: true,
            command: None,
        },
        command(SessionsCommand::List(ListArgs { json: true })),
    ] {
        let capture = Capture::plain();
        succeed(run(&ctx(home.path(), &capture), &args).await);
        let shown = capture.out();
        assert!(!shown.contains("SECRET"), "{shown}");
        let listed: serde_json::Value = serde_json::from_str(&shown).expect("JSON");
        assert_eq!(
            listed,
            serde_json::json!([
                {"name": "plan-one", "kind": "gptdo", "updated_at": "2026-12-08T17:02:00Z",
                 "messages": 1, "preview": "deploy the staging stack", "completed": true},
                {"name": "nightly", "kind": "agent", "updated_at": "2026-12-07T02:00:00Z",
                 "messages": 0, "preview": "audit the dependency tree", "completed": false, "steps": 1},
                {"name": "leaky", "kind": "code", "updated_at": null,
                 "messages": 1, "preview": "my key is «REDACTED»"},
            ])
        );
    }

    let none = tempfile::tempdir().expect("tempdir");
    let capture = Capture::plain();
    succeed(
        run(
            &ctx(none.path(), &capture),
            &SessionsArgs {
                json: true,
                command: None,
            },
        )
        .await,
    );
    assert_eq!(capture.out(), "[]\n");
    assert_eq!(capture.err(), "");
}

#[tokio::test]
async fn show_prints_the_file_itself_as_json_and_the_export_as_markdown() {
    let home = tempfile::tempdir().expect("tempdir");
    write_session(home.path(), "chat-one", CHAT);
    let show = |json, markdown| {
        command(SessionsCommand::Show(ShowArgs {
            session: "chat-one".to_string(),
            json,
            markdown,
        }))
    };

    // `--json` wins over `--markdown`, as in 3.x, and nothing of the file
    // is lost: 3.x printed what it had parsed.
    let raw = Capture::plain();
    succeed(run(&ctx(home.path(), &raw), &show(true, true)).await);
    assert_eq!(raw.out(), format!("{CHAT}\n"));

    let markdown = Capture::plain();
    succeed(run(&ctx(home.path(), &markdown), &show(false, true)).await);
    assert!(
        markdown
            .out()
            .starts_with("# Chat Session: chat-one\n\n**Date:** "),
        "{}",
        markdown.out()
    );
    assert!(markdown.out().contains("### user — 09:30\n\nhello\n"));
    assert!(markdown.out().ends_with('\n') && !markdown.out().ends_with("\n\n\n"));

    let facts = Capture::plain();
    succeed(run(&ctx(home.path(), &facts), &show(false, false)).await);
    assert!(
        facts
            .out()
            .starts_with("name          chat-one\nkind          chat\n")
    );
    assert!(facts.out().ends_with("last message  assistant: hi there\n"));

    let missing = run(
        &ctx(home.path(), &Capture::plain()),
        &command(SessionsCommand::Show(ShowArgs {
            session: "nope".to_string(),
            json: true,
            markdown: false,
        })),
    )
    .await
    .expect_err("no such session");
    let failure = failure_of(missing);
    assert_eq!(failure.message(), "session \"nope\" not found");
    assert_eq!(
        failure.hint(),
        Some("list saved sessions with `gpterminal sessions`")
    );

    // A file that is no session is an error in every form, never output.
    write_session(home.path(), "broken", "{ not json");
    for (json, markdown) in [(true, false), (false, true), (false, false)] {
        let printed = Capture::plain();
        let unreadable = run(
            &ctx(home.path(), &printed),
            &command(SessionsCommand::Show(ShowArgs {
                session: "broken".to_string(),
                json,
                markdown,
            })),
        )
        .await
        .expect_err("not a session");
        let failure = failure_of(unreadable);
        assert!(
            failure
                .message()
                .starts_with("session \"broken\" cannot be read: "),
            "{}",
            failure.message()
        );
        assert_eq!(printed.out(), "");
    }
}

#[tokio::test]
async fn rename_says_which_names_are_stored_and_refuses_a_taken_one() {
    let home = tempfile::tempdir().expect("tempdir");
    write_session(home.path(), "chat-one", CHAT);
    write_session(home.path(), "plan-one", GPTDO);
    let rename = |old: &str, new: &str| {
        command(SessionsCommand::Rename(RenameArgs {
            old: old.to_string(),
            new: new.to_string(),
        }))
    };

    let capture = Capture::plain();
    let ctx = ctx(home.path(), &capture);
    succeed(run(&ctx, &rename("chat-one", "my chat!!")).await);
    assert_eq!(capture.out(), "✓ renamed session chat-one to my_chat\n");
    assert!(exists(home.path(), "my_chat") && !exists(home.path(), "chat-one"));

    let taken = failure_of(
        run(&ctx, &rename("my_chat", "plan-one"))
            .await
            .expect_err("the name is taken"),
    );
    assert_eq!(taken.message(), "session \"plan-one\" already exists");
    assert!(exists(home.path(), "my_chat"));

    let same = Capture::plain();
    succeed(
        run(
            &self::ctx(home.path(), &same),
            &rename("my_chat", "my chat"),
        )
        .await,
    );
    assert_eq!(same.out(), "· session my_chat already has that name\n");
}

#[tokio::test]
async fn delete_checks_the_session_first_and_only_y_deletes() {
    let home = tempfile::tempdir().expect("tempdir");
    write_session(home.path(), "plan-one", GPTDO);
    let delete = |session: &str, yes| {
        command(SessionsCommand::Delete(DeleteArgs {
            session: session.to_string(),
            yes,
        }))
    };

    // 3.x asked about a name before it knew whether anything had it.
    let asked_nothing = at_a_terminal(&[KeyCode::Char('y')]);
    let missing = run(&ctx(home.path(), &asked_nothing), &delete("nope", false))
        .await
        .expect_err("no such session");
    assert_eq!(failure_of(missing).message(), "session \"nope\" not found");
    assert_eq!(asked_nothing.err(), "");

    for key in [KeyCode::Enter, KeyCode::Char('n'), KeyCode::Char('j')] {
        let capture = at_a_terminal(&[key]);
        let exit = run(&ctx(home.path(), &capture), &delete("plan-one", false))
            .await
            .expect("declining is a status");
        assert_eq!(format!("{exit:?}"), status(1), "{key:?}");
        assert!(
            capture
                .err()
                .contains("Delete the gptdo session plan-one for good?"),
            "{}",
            capture.err()
        );
        assert!(capture.err().contains("nothing was deleted"));
        assert!(exists(home.path(), "plan-one"), "{key:?}");
    }

    let interrupted = at_a_terminal(&[KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)]);
    let exit = run(&ctx(home.path(), &interrupted), &delete("plan-one", false))
        .await
        .expect("an interruption is a status");
    assert_eq!(format!("{exit:?}"), status(130));
    assert!(exists(home.path(), "plan-one"));

    let agreed = at_a_terminal(&[KeyCode::Char('y')]);
    let exit = run(&ctx(home.path(), &agreed), &delete("plan-one", false))
        .await
        .expect("delete");
    assert_eq!(format!("{exit:?}"), status(0));
    assert_eq!(agreed.out(), "✓ deleted session plan-one\n");
    assert!(!exists(home.path(), "plan-one"));
}

#[tokio::test]
async fn without_a_terminal_only_yes_deletes_and_abort_is_the_same_deletion() {
    let home = tempfile::tempdir().expect("tempdir");
    write_session(home.path(), "nightly", AGENT);
    write_session(home.path(), "broken", "{ not json");

    let piped = Capture::plain();
    let exit = delete(&ctx(home.path(), &piped), "nightly", false)
        .await
        .expect("nobody to ask");
    assert_eq!(format!("{exit:?}"), status(1));
    assert!(
        piped
            .err()
            .ends_with("· nothing was deleted; pass `--yes` to delete without being asked\n"),
        "{}",
        piped.err()
    );
    assert!(exists(home.path(), "nightly"));

    let aborted = Capture::plain();
    let exit = crate::commands::abort::run(
        &ctx(home.path(), &aborted),
        &crate::cli::abort::AbortArgs {
            session: "nightly".to_string(),
            yes: true,
        },
    )
    .await
    .expect("abort");
    assert_eq!(format!("{exit:?}"), status(0));
    assert_eq!(aborted.out(), "✓ deleted session nightly\n");
    assert_eq!(aborted.err(), "");
    assert!(!exists(home.path(), "nightly"));

    // The error for a file that is no session says that deleting it is the
    // way out, so deleting it has to work.
    let asked = at_a_terminal(&[KeyCode::Char('y')]);
    succeed(delete(&ctx(home.path(), &asked), "broken", false).await);
    assert!(
        asked
            .err()
            .contains("Delete the unreadable session file broken.json for good?"),
        "{}",
        asked.err()
    );
    assert_eq!(asked.out(), "✓ deleted the session file broken.json\n");
    assert!(!exists(home.path(), "broken"));
}

#[tokio::test]
async fn json_asked_of_sessions_itself_reaches_show_and_is_refused_where_there_is_none() {
    let home = tempfile::tempdir().expect("tempdir");
    write_session(home.path(), "chat-one", CHAT);
    let before = |command: SessionsCommand| SessionsArgs {
        json: true,
        command: Some(command),
    };

    // `sessions --json show chat-one` printed the facts as text.
    let shown = Capture::plain();
    succeed(
        run(
            &ctx(home.path(), &shown),
            &before(SessionsCommand::Show(ShowArgs {
                session: "chat-one".to_string(),
                json: false,
                markdown: false,
            })),
        )
        .await,
    );
    assert_eq!(shown.out(), format!("{CHAT}\n"));

    let refused = [
        (
            "rename",
            SessionsCommand::Rename(RenameArgs {
                old: "chat-one".to_string(),
                new: "chat-two".to_string(),
            }),
        ),
        (
            "delete",
            SessionsCommand::Delete(DeleteArgs {
                session: "chat-one".to_string(),
                yes: true,
            }),
        ),
    ];
    for (subcommand, command) in refused {
        let printed = Capture::plain();
        let failure = failure_of(
            run(&ctx(home.path(), &printed), &before(command))
                .await
                .expect_err("there is no JSON to print"),
        );
        assert_eq!(
            failure.message(),
            format!("`sessions {subcommand}` has no JSON output")
        );
        assert_eq!(failure.exit_code(), 2);
        assert_eq!(printed.out(), "");
        assert!(
            exists(home.path(), "chat-one"),
            "{subcommand} did nothing before it was refused"
        );
    }
}

#[tokio::test]
async fn json_stays_json_whatever_characters_a_session_holds() {
    // Written raw into the file, as serde_json does: an isolate, a line
    // separator and DEL. The printer spells each as `\u{..}` for a
    // terminal, which no JSON parser takes.
    let text = "the file \u{2068}report.pdf\u{2069} is\u{2028}ready\u{7f}";
    let file = format!(
        r#"{{"kind":"chat","name":"marked","updated_at":"2026-12-09T08:30:24Z","chat":{{"transcript":[{{"role":"assistant","content":"{text}"}}]}}}}"#
    );
    let home = tempfile::tempdir().expect("tempdir");
    write_session(home.path(), "marked", &file);

    let listed = Capture::plain();
    succeed(
        run(
            &ctx(home.path(), &listed),
            &SessionsArgs {
                json: true,
                command: None,
            },
        )
        .await,
    );
    assert!(listed.out().is_ascii(), "{}", listed.out());
    let list: serde_json::Value = serde_json::from_str(&listed.out()).expect("JSON");
    // A preview is one line: the separator became a space and DEL went.
    assert_eq!(
        list[0]["preview"],
        "the file \u{2068}report.pdf\u{2069} is ready"
    );

    let shown = Capture::plain();
    succeed(
        run(
            &ctx(home.path(), &shown),
            &command(SessionsCommand::Show(ShowArgs {
                session: "marked".to_string(),
                json: true,
                markdown: false,
            })),
        )
        .await,
    );
    assert!(shown.out().is_ascii(), "{}", shown.out());
    let printed: serde_json::Value = serde_json::from_str(&shown.out()).expect("JSON");
    let stored: serde_json::Value = serde_json::from_str(&file).expect("JSON");
    assert_eq!(printed, stored, "the file's document, value for value");
}

#[tokio::test]
async fn a_file_with_no_session_name_is_deleted_by_its_file_name() {
    let home = tempfile::tempdir().expect("tempdir");
    let sessions = home.path().join("sessions");
    write_session(home.path(), "my chat", CHAT);
    write_session(home.path(), "notes v2", "not a session");

    // Without `.json`, as the name reads; with it, as the list prints it.
    for (typed, file_name) in [
        ("my chat", "my chat.json"),
        ("notes v2.json", "notes v2.json"),
    ] {
        let asked = at_a_terminal(&[KeyCode::Char('y')]);
        succeed(delete(&ctx(home.path(), &asked), typed, false).await);
        assert!(
            asked.err().contains(&format!(
                "Delete the unreadable session file {file_name} for good?"
            )),
            "{}",
            asked.err()
        );
        assert_eq!(
            asked.out(),
            format!("✓ deleted the session file {file_name}\n")
        );
        assert!(!sessions.join(file_name).exists());
    }

    // A session comes before a file that merely reads like its name, and a
    // name nothing answers to is still an error.
    write_session(home.path(), "my chat", "not a session");
    write_session(home.path(), "my_chat", GPTDO);
    let session_first = Capture::plain();
    succeed(delete(&ctx(home.path(), &session_first), "my chat", true).await);
    assert_eq!(session_first.out(), "✓ deleted session my_chat\n");
    assert!(sessions.join("my chat.json").exists());

    let missing = delete(&ctx(home.path(), &Capture::plain()), "elsewhere", true)
        .await
        .expect_err("nothing has that name");
    assert_eq!(
        failure_of(missing).message(),
        "session \"elsewhere\" not found"
    );
    let outside = delete(&ctx(home.path(), &Capture::plain()), "../memory", true)
        .await
        .expect_err("only files among the sessions can be named");
    assert_eq!(
        failure_of(outside).message(),
        "session \"memory\" not found"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_file_that_cannot_be_opened_and_a_link_to_nothing_are_deleted_too() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().expect("tempdir");
    let sessions = home.path().join("sessions");
    write_session(home.path(), "locked", GPTDO);
    std::fs::set_permissions(
        sessions.join("locked.json"),
        std::fs::Permissions::from_mode(0o000),
    )
    .expect("chmod");
    std::os::unix::fs::symlink(sessions.join("gone.json"), sessions.join("dangling.json"))
        .expect("link");

    for name in ["locked", "dangling"] {
        let printed = Capture::plain();
        succeed(delete(&ctx(home.path(), &printed), name, true).await);
        assert_eq!(
            printed.out(),
            format!("✓ deleted the session file {name}.json\n")
        );
        assert!(
            sessions
                .join(format!("{name}.json"))
                .symlink_metadata()
                .is_err(),
            "{name}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_deletion_the_directory_refuses_names_the_file() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().expect("tempdir");
    let sessions = home.path().join("sessions");
    write_session(home.path(), "plan-one", GPTDO);
    let allow = |mode| {
        std::fs::set_permissions(&sessions, std::fs::Permissions::from_mode(mode)).expect("chmod");
    };
    allow(0o500);
    if tempfile::tempfile_in(&sessions).is_ok() {
        // Root writes wherever it likes; there is nothing to refuse.
        allow(0o700);
        return;
    }
    let refused = delete(&ctx(home.path(), &Capture::plain()), "plan-one", true).await;
    allow(0o700);
    let failure = failure_of(refused.expect_err("the directory is read-only"));
    assert_eq!(
        failure.message(),
        format!("cannot delete {}", sessions.join("plan-one.json").display())
    );
    assert_eq!(
        failure.hint(),
        Some(
            format!(
                "deleting a file needs write access to its directory, {}",
                sessions.display()
            )
            .as_str()
        )
    );
    assert!(exists(home.path(), "plan-one"));
}
