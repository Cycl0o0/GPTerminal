use std::fs;
use std::path::PathBuf;

use gpterminal_core::settings::Effort;

use super::*;
use crate::commands::read::testing::Rig;
use crate::commands::review::git::testing::{git, repository};

fn args(staged: bool, paths: &[&str]) -> ExplainDiffArgs {
    ExplainDiffArgs {
        paths: paths.iter().map(PathBuf::from).collect(),
        staged,
    }
}

fn failure(error: anyhow::Error) -> Failure {
    crate::report::failure_of(error)
}

#[tokio::test]
async fn a_piped_diff_is_explained_as_it_came() {
    let rig = Rig::piped();
    let outside = tempfile::tempdir().unwrap();
    let piped = "diff --git a/x b/x\n+added".to_owned();
    let message = material(&rig.ctx, outside.path(), &args(false, &[]), Some(piped))
        .await
        .unwrap();
    assert_eq!(
        message,
        "Explain this piped git diff.\n\n```diff\ndiff --git a/x b/x\n+added\n```"
    );
}

#[tokio::test]
async fn the_diff_comes_from_the_work_tree_the_index_or_the_paths_named() {
    let rig = Rig::piped();
    let repo = repository();
    let dir = repo.path();
    fs::create_dir(dir.join("src")).unwrap();
    fs::write(dir.join("src/lib.rs"), "fn a() {}\n").unwrap();
    git(dir, &["add", "src/lib.rs"]);
    git(dir, &["commit", "--quiet", "-m", "second"]);
    fs::write(dir.join("src/lib.rs"), "fn b() {}\n").unwrap();
    fs::write(dir.join("notes.txt"), "changed\n").unwrap();

    let all = material(&rig.ctx, dir, &args(false, &[]), None)
        .await
        .unwrap();
    assert!(all.starts_with("Explain this working tree git diff.\n\n```diff\ndiff --git "));
    assert!(all.contains("notes.txt") && all.contains("src/lib.rs"));

    let limited = material(&rig.ctx, dir, &args(false, &["src"]), None)
        .await
        .unwrap();
    assert!(limited.contains("src/lib.rs") && !limited.contains("notes.txt"));

    git(dir, &["add", "notes.txt"]);
    let staged = material(&rig.ctx, dir, &args(true, &[]), None)
        .await
        .unwrap();
    assert!(staged.starts_with("Explain this staged git diff."));
    assert!(staged.contains("notes.txt") && !staged.contains("src/lib.rs"));
}

#[tokio::test]
async fn no_diff_is_an_error_in_the_words_scripts_know() {
    let rig = Rig::piped();
    let outside = tempfile::tempdir().unwrap();
    let no_repo = material(&rig.ctx, outside.path(), &args(false, &[]), None)
        .await
        .unwrap_err();
    assert_eq!(failure(no_repo).message(), "not inside a git repository");

    let repo = repository();
    let dir = repo.path();
    let clean = material(&rig.ctx, dir, &args(false, &[]), None)
        .await
        .unwrap_err();
    assert_eq!(failure(clean).message(), "no diff to explain");
    let unstaged = material(&rig.ctx, dir, &args(true, &[]), None)
        .await
        .unwrap_err();
    assert_eq!(failure(unstaged).message(), "no staged diff to explain");

    fs::write(dir.join("notes.txt"), "changed\n").unwrap();
    git(dir, &["add", "notes.txt"]);
    let staged = failure(
        material(&rig.ctx, dir, &args(false, &[]), None)
            .await
            .unwrap_err(),
    );
    assert_eq!(staged.message(), "no diff to explain");
    assert_eq!(
        staged.hint(),
        Some("the changes are staged: run `gpterminal explain-diff --staged`")
    );
}

#[tokio::test]
async fn a_diff_too_long_to_send_is_cut_and_the_user_is_told() {
    let rig = Rig::piped();
    let outside = tempfile::tempdir().unwrap();
    let piped = format!("+{}", "a".repeat(MAX_EXPLAINED_CHARS + 10));
    let message = material(&rig.ctx, outside.path(), &args(false, &[]), Some(piped))
        .await
        .unwrap();
    assert!(message.ends_with("a\n...[truncated]\n```"));
    assert!(message.len() < MAX_EXPLAINED_CHARS + 100);
    assert_eq!(
        rig.err(),
        "! the diff is 120011 characters long; only the first 120000 are sent\n"
    );
}

#[tokio::test]
async fn the_explanation_is_asked_for_quickly_and_printed_alone() {
    let rig = Rig::configured("effort: max\n");
    rig.answers("The change adds a line.");
    explain(
        &rig.ctx,
        &rig.client(),
        "Explain this piped git diff.\n\n```diff\n+a\n```".to_owned(),
    )
    .await
    .unwrap();

    assert_eq!(rig.out(), "The change adds a line.\n");
    assert_eq!(rig.err(), "");
    let (system, user, request) = rig.sent();
    assert!(system.starts_with("You are GPTerminal's git diff explainer.\n"));
    assert!(system.contains("[System Context]"));
    assert!(user.starts_with("Explain this piped git diff."));
    assert_eq!(request.effort, Effort::Low);
}
