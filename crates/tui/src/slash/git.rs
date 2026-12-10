//! `/diff` and `/status`, and the branch the full-screen UI's header names.

use std::path::Path;
use std::time::Duration;

use gpterminal_exec::{FilterError, LookingGit, Output};
use gpterminal_ui::components::{ErrorBlock, Status};
use gpterminal_ui::diff;
use tokio_util::sync::CancellationToken;

use super::Shown;

/// Git answers at once or not at all; a hung one must not hold the prompt.
const GIT_TIMEOUT: Duration = Duration::from_secs(10);

/// The uncommitted changes of the project in `work_dir`.
pub async fn diff(work_dir: &Path, cancel: &CancellationToken) -> Shown {
    // Neither an external diff program, a text conversion filter nor a look
    // into a submodule's work tree: the first two are commands the
    // repository's configuration names, the last a git under the
    // submodule's own.
    const DIFF: [&str; 6] = [
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--submodule=short",
        "--ignore-submodules=dirty",
    ];
    let looking = match looking(work_dir, cancel).await {
        Ok(looking) => looking,
        Err(reason) => return Shown::Failure(ErrorBlock::new(format!("git diff: {reason}"))),
    };
    // Asked first: outside a repository `git diff` compares files and its
    // complaint is about how to call it, not about where it was called.
    if let Err(reason) = git(&looking, &["rev-parse", "--is-inside-work-tree"]).await {
        return Shown::Failure(ErrorBlock::new(format!("git diff: {reason}")));
    }
    let against_head = [&DIFF[..], &["HEAD"]].concat();
    let text = match git(&looking, &against_head).await {
        Ok(text) => Ok(text),
        // A repository without a commit has no HEAD to compare with.
        Err(_) => git(&looking, &DIFF).await,
    };
    match text {
        Ok(text) if text.trim().is_empty() => Shown::Status(Status::info("no uncommitted changes")),
        Ok(text) => {
            let files = diff::parse(&text);
            if files.is_empty() {
                Shown::Output(text)
            } else {
                Shown::Diff(files)
            }
        }
        Err(reason) => Shown::Failure(ErrorBlock::new(format!("git diff: {reason}"))),
    }
}

/// The state of the working tree of the project in `work_dir`.
pub async fn status(work_dir: &Path, cancel: &CancellationToken) -> Shown {
    let status = ["status", "--short", "--branch", "--ignore-submodules=dirty"];
    let answer = match looking(work_dir, cancel).await {
        Ok(looking) => git(&looking, &status).await,
        Err(reason) => Err(reason),
    };
    match answer {
        Ok(text) if text.lines().count() <= 1 => Shown::Status(Status::info(format!(
            "working tree clean ({})",
            text.trim().trim_start_matches("## ")
        ))),
        Ok(text) => Shown::Output(text),
        Err(reason) => Shown::Failure(ErrorBlock::new(format!("git status: {reason}"))),
    }
}

/// The branch the project in `work_dir` is on; `None` outside a repository
/// and on a detached head.
pub async fn branch(work_dir: &Path, cancel: &CancellationToken) -> Option<String> {
    let looking = looking(work_dir, cancel).await.ok()?;
    git(&looking, &["symbolic-ref", "--short", "-q", "HEAD"])
        .await
        .ok()
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
}

/// git for the project in `work_dir`, unable to start any program the
/// repository's configuration names.
async fn looking(work_dir: &Path, cancel: &CancellationToken) -> Result<LookingGit, String> {
    LookingGit::open(work_dir, GIT_TIMEOUT, cancel.clone())
        .await
        .map_err(|error| match error {
            FilterError::Unlisted(output) => said(&output),
            other => other.to_string(),
        })
}

async fn git(looking: &LookingGit, arguments: &[&str]) -> Result<String, String> {
    let output = looking
        .command()
        .args(arguments)
        .output()
        .await
        .map_err(|error| error.to_string())?;
    if output.success() {
        Ok(output.stdout_text())
    } else {
        Err(said(&output))
    }
}

/// The first line of what git said about a failure.
fn said(output: &Output) -> String {
    let said = output.stderr_text();
    match said.trim().lines().next() {
        Some(line) => line.trim_start_matches("fatal: ").to_owned(),
        None => "git failed without saying why".to_owned(),
    }
}
