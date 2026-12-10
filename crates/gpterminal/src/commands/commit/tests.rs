use std::fs;

use crossterm::event::KeyCode;
use gpterminal_core::settings::Effort;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::commands::read::testing::Rig;
use crate::commands::review::git::testing::{git, repository};

fn args(apply: bool) -> CommitArgs {
    CommitArgs {
        conventional: false,
        apply,
        yes: false,
    }
}

#[test]
fn a_plain_reply_is_the_message() {
    assert_eq!(
        message_of("fix: close the file\n").as_deref(),
        Some("fix: close the file")
    );
    assert_eq!(message_of("  \n\n").as_deref(), None);
    assert_eq!(message_of("```\n```").as_deref(), None);
}

#[test]
fn a_fence_goes_with_its_info_string_and_the_body_stays_a_body() {
    // 3.x made `text feat: add file adds f.txt more` of this reply.
    let reply = "```text\nfeat: add file\n\n- adds f.txt\n- more\n```";
    assert_eq!(
        message_of(reply).as_deref(),
        Some("feat: add file\n\n- adds f.txt\n- more")
    );
    let prose_around = "Here is the message:\n```\nfix: close the file\n```\nHope that helps.";
    assert_eq!(
        message_of(prose_around).as_deref(),
        Some("fix: close the file")
    );
}

#[test]
fn a_body_is_set_off_from_the_subject_by_one_blank_line() {
    assert_eq!(
        message_of("refactor: split parser\nThe lexer moves out.\n\n\nNo behaviour change.  ")
            .as_deref(),
        Some("refactor: split parser\n\nThe lexer moves out.\n\n\nNo behaviour change.")
    );
}

#[test]
fn a_subject_loses_the_list_mark_and_the_quotes_around_it() {
    for wrapped in [
        "- fix: close the file",
        "* fix: close the file",
        "\"fix: close the file\"",
        "`fix: close the file`",
        "- 'fix: close the file'",
    ] {
        assert_eq!(
            message_of(wrapped).as_deref(),
            Some("fix: close the file"),
            "{wrapped}"
        );
    }
    // Quotes that belong to the subject stay.
    assert_eq!(
        message_of("fix: handle \"quoted\" names").as_deref(),
        Some("fix: handle \"quoted\" names")
    );
    assert_eq!(
        message_of("\"a\" and \"b\"").as_deref(),
        Some("\"a\" and \"b\"")
    );
}

#[test]
fn what_is_committed_is_what_was_shown() {
    // An escape sequence that would hide the rest of the line in a
    // terminal, a direction override, and Windows line ends.
    let reply = "fix: close the file\u{1b}[8m rm -rf\u{1b}[0m\r\n\r\n\u{202e}body\ttext\r\n";
    assert_eq!(
        message_of(reply).as_deref(),
        Some("fix: close the file[8m rm -rf[0m\n\nbody\ttext")
    );
}

#[tokio::test]
async fn without_staged_changes_no_message_is_asked_for() {
    let outside = tempfile::tempdir().unwrap();
    let no_repo = Git::open(outside.path(), CancellationToken::new())
        .await
        .err()
        .unwrap();
    assert_eq!(no_repo.to_string(), "not inside a git repository");

    let repo = repository();
    fs::write(repo.path().join("notes.txt"), "not staged\n").unwrap();
    let looking = Git::open(repo.path(), CancellationToken::new())
        .await
        .unwrap();
    let nothing = crate::report::failure_of(staged_diff(&looking).await.unwrap_err());
    assert_eq!(
        nothing.message(),
        "no staged diff to generate a commit message from"
    );
    assert_eq!(
        nothing.hint(),
        Some("stage the changes to commit with `git add`")
    );
}

#[tokio::test]
async fn standard_output_is_the_message_and_nothing_else() {
    let rig = Rig::configured("effort: high\n");
    let repo = repository();
    let dir = repo.path();
    fs::write(dir.join("notes.txt"), "one\ntwo\nthree\n").unwrap();
    git(dir, &["add", "notes.txt"]);
    let looking = Git::open(dir, CancellationToken::new()).await.unwrap();
    let diff = staged_diff(&looking).await.unwrap();
    rig.answers("```\nAdd a third note\n```\n");

    let code = commit(&rig.ctx, &rig.client(), &looking, dir, &diff, &args(false))
        .await
        .unwrap();

    assert_eq!(code, ExitCode::SUCCESS);
    assert_eq!(rig.out(), "Add a third note\n");
    assert_eq!(rig.err(), "");
    let (system, user, request) = rig.sent();
    assert!(system.contains("- Return only a concise git commit subject line.\n"));
    assert!(system.contains("[System Context]"));
    assert!(user.starts_with(
        "Generate a commit message for this staged diff.\n\n```diff\ndiff --git a/notes.txt"
    ));
    assert!(user.ends_with("+three\n```"));
    assert_eq!(request.effort, Effort::Low);
    assert_eq!(git(dir, &["log", "--format=%s"]), "first\n");
}

#[tokio::test]
async fn a_conventional_subject_is_asked_for_on_request() {
    let rig = Rig::piped();
    rig.answers("feat: add a note");
    let message = write_message(&rig.ctx, &rig.client(), "the diff".into(), true)
        .await
        .unwrap();
    assert_eq!(message, "feat: add a note");
    let (system, _, _) = rig.sent();
    assert!(system.contains("- Return only a concise conventional commit subject line like feat:"));
}

#[tokio::test]
async fn a_reply_without_a_message_is_an_error_with_a_next_step() {
    let rig = Rig::piped();
    rig.answers("```\n\n```");
    let failed = write_message(&rig.ctx, &rig.client(), "the diff".into(), false)
        .await
        .unwrap_err();
    let failed = crate::report::failure_of(failed);
    assert_eq!(failed.message(), "the model returned no commit message");
    assert!(failed.hint().is_some());
}

#[tokio::test]
async fn a_long_diff_is_cut_below_the_list_of_every_staged_file() {
    let rig = Rig::piped();
    let repo = repository();
    let dir = repo.path();
    fs::write(dir.join("big.lock"), "x".repeat(MAX_DIFF_CHARS + 100)).unwrap();
    fs::write(dir.join("zz-small.txt"), "small\n").unwrap();
    git(dir, &["add", "big.lock", "zz-small.txt"]);
    let looking = Git::open(dir, CancellationToken::new()).await.unwrap();
    let diff = staged_diff(&looking).await.unwrap();

    let message = staged_changes(&rig.ctx, &looking, &diff).await.unwrap();

    assert!(message.contains("Every staged file:\n```\nA\tbig.lock\nA\tzz-small.txt\n```"));
    assert!(message.contains("The start of the diff:\n```diff\ndiff --git a/big.lock"));
    assert!(message.ends_with("x\n...[truncated]\n```"));
    // The diff of the second file is past the cut; its name is not.
    assert_eq!(message.matches("zz-small.txt").count(), 1);
    assert!(
        rig.err().starts_with("! the staged diff is 120"),
        "{}",
        rig.err()
    );
}

#[tokio::test]
async fn declining_or_having_nobody_to_ask_creates_no_commit() {
    let repo = repository();
    let dir = repo.path();
    fs::write(dir.join("notes.txt"), "one\ntwo\nthree\n").unwrap();
    git(dir, &["add", "notes.txt"]);
    let looking = Git::open(dir, CancellationToken::new()).await.unwrap();
    let diff = staged_diff(&looking).await.unwrap();

    // Enter takes the default, which is no; so does a key that is no answer.
    for key in [KeyCode::Enter, KeyCode::Char('n'), KeyCode::Char('x')] {
        let rig = Rig::at_terminal(&[key]);
        rig.answers("Add a third note");
        let code = commit(&rig.ctx, &rig.client(), &looking, dir, &diff, &args(true))
            .await
            .unwrap();
        assert_eq!(code, ExitCode::FAILURE, "{key:?}");
        assert_eq!(rig.out(), "Add a third note\n");
        assert!(
            rig.err().ends_with("- no commit was created\n"),
            "{}",
            rig.err()
        );
    }

    // With standard output redirected, the message is shown with the
    // question as well.
    let rig = Rig::redirected(&[KeyCode::Char('n')]);
    rig.answers("Add a third note");
    let code = commit(&rig.ctx, &rig.client(), &looking, dir, &diff, &args(true))
        .await
        .unwrap();
    assert_eq!(code, ExitCode::FAILURE);
    assert_eq!(rig.out(), "Add a third note\n");
    let err = rig.err();
    let message_at = err
        .find("Add a third note\n")
        .expect("the message on standard error");
    let question_at = err.find("Create a commit with this message?").unwrap();
    assert!(message_at < question_at, "{err}");

    // No terminal: 3.x read the end of input as yes and committed.
    let rig = Rig::piped();
    rig.answers("Add a third note");
    let unasked = commit(&rig.ctx, &rig.client(), &looking, dir, &diff, &args(true))
        .await
        .unwrap_err();
    let unasked = crate::report::failure_of(unasked);
    assert_eq!(unasked.message(), "no commit was created");
    assert_eq!(
        unasked.hint(),
        Some("pass `--yes` to commit without being asked")
    );
    assert_eq!(unasked.exit_code(), 1);

    assert_eq!(git(dir, &["log", "--format=%s"]), "first\n");
}
