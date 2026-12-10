//! What `review`, `explain-diff` and `commit` ask git: whether the directory
//! is in a repository, and for a diff. Every call here only looks, through
//! [`LookingGit`], which keeps git from starting any program a repository's
//! configuration names; the diff's own arguments refuse external diff
//! tools, text conversions and the look into submodules' work trees, so a
//! submodule is not marked `-dirty`.
//!
//! git prints a bare header for a file whose timestamps differ from the
//! recorded ones and whose content does not, once it may no longer refresh
//! the index; that header is taken out of the diff again.
//!
//! The diff is git's standard output alone, without colour. 3.x read stdout
//! and stderr as one text, so a warning from git became part of the diff.

use std::path::{Path, PathBuf};
use std::time::Duration;

use gpterminal_core::Failure;
use gpterminal_exec::{FilterError, LookingGit, Output, ProcessError, Program};
use tokio_util::sync::CancellationToken;

/// A diff takes well under a second; this ends one that hangs on a network
/// file system instead of holding the command forever.
const TIMEOUT: Duration = Duration::from_secs(60);

const DIFF: [&str; 6] = [
    "diff",
    "--no-ext-diff",
    "--no-textconv",
    "--no-color",
    "--submodule=short",
    "--ignore-submodules=dirty",
];

/// git, looking at the repository `dir` lies in.
pub(in crate::commands) struct Git {
    git: LookingGit,
}

impl Git {
    /// git for the repository `dir` lies in. Fails unless `dir` is inside
    /// the work tree of one.
    pub(in crate::commands) async fn open(
        dir: &Path,
        cancel: CancellationToken,
    ) -> anyhow::Result<Git> {
        let git =
            LookingGit::open(dir, TIMEOUT, cancel)
                .await
                .map_err(|error| -> anyhow::Error {
                    match error {
                        FilterError::Process(error) => error.into(),
                        FilterError::Unlisted(asked) => failed("git config", &asked).into(),
                        FilterError::Unnamable(_) => Failure::new(error.to_string())
                            .with_hint("rename the filter with `git config --rename-section`")
                            .into(),
                        FilterError::TooMany | FilterError::NotUtf8 => {
                            Failure::new(error.to_string()).into()
                        }
                    }
                })?;
        let git = Git { git };
        git.require_work_tree().await?;
        Ok(git)
    }

    fn looking(&self) -> Program {
        self.git.command()
    }

    async fn query(&self, args: &[&str], paths: &[PathBuf]) -> Result<Output, ProcessError> {
        let mut git = self.looking().args(args);
        if !paths.is_empty() {
            git = git.arg("--").args(paths);
        }
        git.output().await
    }

    /// Fails unless the directory is inside the work tree of a repository.
    async fn require_work_tree(&self) -> anyhow::Result<()> {
        let asked = self
            .looking()
            // git's reason for a refusal is read below, so it is asked for
            // in the one language its messages are sure to be in.
            .env("LC_ALL", "C")
            .args(["rev-parse", "--is-inside-work-tree"])
            .output()
            .await?;
        if asked.success() && asked.stdout_text().trim() == "true" {
            return Ok(());
        }
        // Inside the `.git` directory, or nowhere near one. Anything else
        // git refuses for is a repository it will not read as it stands (a
        // broken configuration, an owner it does not trust), and it says
        // what to do about that better than "no repository" would.
        if asked.success() || asked.stderr_text().contains("not a git repository") {
            Err(Failure::new("not inside a git repository").into())
        } else {
            Err(failed("git rev-parse", &asked).into())
        }
    }

    /// The changes of the work tree against the index, or with `staged` of
    /// the index against the last commit, limited to `paths` when there are
    /// any. Empty when there is no change.
    pub(in crate::commands) async fn diff(
        &self,
        staged: bool,
        paths: &[PathBuf],
    ) -> anyhow::Result<String> {
        let mut args = DIFF.to_vec();
        if staged {
            args.push("--staged");
        }
        let asked = self.query(&args, paths).await?;
        if !asked.success() {
            return Err(failed("git diff", &asked).into());
        }
        Ok(changed_only(&asked.stdout_text()))
    }

    /// Whether anything is staged. False also when git cannot say.
    pub(in crate::commands) async fn has_staged_changes(&self) -> bool {
        let mut args = DIFF.to_vec();
        args.extend(["--staged", "--quiet"]);
        // `--quiet` answers with the status: 1 for a difference.
        matches!(self.query(&args, &[]).await, Ok(asked) if asked.code == Some(1))
    }

    /// The staged files, one per line with the kind of change before the
    /// name. `None` when git cannot say.
    pub(in crate::commands) async fn staged_files(&self) -> Option<String> {
        let mut args = DIFF.to_vec();
        args.extend(["--staged", "--name-status"]);
        let asked = self.query(&args, &[]).await.ok()?;
        asked.success().then(|| asked.stdout_text())
    }
}

/// `diff` without the entries that consist of their `diff --git` line
/// alone. That is how git lists a file that has not changed but looks
/// touched, once it may no longer refresh the index: an entry with any
/// change has at least one more line (a hunk, a mode, a rename).
fn changed_only(diff: &str) -> String {
    let mut kept = String::with_capacity(diff.len());
    let mut bare_header = None;
    for line in diff.split_inclusive('\n') {
        // A line of a file's content never starts a line of the diff: it
        // follows a space, a plus or a minus.
        if line.starts_with("diff --git ") {
            bare_header = Some(line);
            continue;
        }
        if let Some(header) = bare_header.take() {
            kept.push_str(header);
        }
        kept.push_str(line);
    }
    kept
}

/// Why a git command did not give its answer, in git's own words.
fn failed(what: &str, asked: &Output) -> Failure {
    if asked.timed_out {
        return Failure::new(format!(
            "{what} did not finish within {} seconds",
            TIMEOUT.as_secs()
        ));
    }
    let said = asked.stderr_text();
    let said = said.trim();
    let said = said.strip_prefix("fatal: ").unwrap_or(said);
    if said.is_empty() {
        Failure::new(format!("{what} failed"))
    } else {
        Failure::new(format!("{what} failed: {said}"))
    }
}

#[cfg(test)]
pub(in crate::commands) mod testing {
    //! A repository of a test's own. Its git ignores the configuration of
    //! the machine and the user, so a signing key or a hook of theirs is
    //! never used.

    use std::path::Path;

    use gpterminal_exec::Program;

    /// Runs git in `dir` and returns its standard output.
    pub(in crate::commands) fn git(dir: &Path, args: &[&str]) -> String {
        let ran = Program::new("git")
            .args(args)
            .current_dir(dir)
            .env(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            )
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output_blocking()
            .expect("git runs");
        assert!(ran.success(), "git {args:?}: {}", ran.stderr_text());
        ran.stdout_text()
    }

    /// A repository with one committed file, `notes.txt`.
    pub(in crate::commands) fn repository() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("temporary directory");
        git(dir.path(), &["init", "--quiet", "--initial-branch=main"]);
        std::fs::write(dir.path().join("notes.txt"), "one\ntwo\n").expect("write");
        git(dir.path(), &["add", "notes.txt"]);
        git(dir.path(), &["commit", "--quiet", "-m", "first"]);
        dir
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::testing::{git, repository};
    use super::*;

    async fn looking_at(dir: &Path) -> Git {
        match Git::open(dir, CancellationToken::new()).await {
            Ok(git) => git,
            Err(error) => panic!("{} is a repository: {error}", dir.display()),
        }
    }

    async fn refused(dir: &Path) -> String {
        match Git::open(dir, CancellationToken::new()).await {
            Ok(_) => panic!("{} is no repository git reads", dir.display()),
            Err(error) => error.to_string(),
        }
    }

    #[tokio::test]
    async fn a_directory_outside_a_repository_is_refused_by_name() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(refused(dir.path()).await, "not inside a git repository");
        let repo = repository();
        looking_at(repo.path()).await;
        let inside = repo.path().join(".git");
        assert_eq!(refused(&inside).await, "not inside a git repository");
    }

    #[tokio::test]
    async fn a_repository_git_will_not_read_is_not_called_missing() {
        let repo = repository();
        fs::write(repo.path().join(".git/config"), "[core\n").unwrap();
        let refused = refused(repo.path()).await;
        assert!(refused.starts_with("git config failed: "), "{refused}");
        assert!(refused.contains("config"), "{refused}");
    }

    #[tokio::test]
    async fn the_work_tree_and_the_index_are_diffed_apart() {
        let repo = repository();
        let looking = looking_at(repo.path()).await;
        assert_eq!(looking.diff(false, &[]).await.unwrap(), "");
        assert!(!looking.has_staged_changes().await);

        fs::write(repo.path().join("notes.txt"), "one\ntwo\nthree\n").unwrap();
        let unstaged = looking.diff(false, &[]).await.unwrap();
        assert!(unstaged.starts_with("diff --git a/notes.txt b/notes.txt\n"));
        assert!(unstaged.contains("\n+three\n"));
        assert_eq!(looking.diff(true, &[]).await.unwrap(), "");

        git(repo.path(), &["add", "notes.txt"]);
        assert_eq!(looking.diff(false, &[]).await.unwrap(), "");
        assert!(
            looking
                .diff(true, &[])
                .await
                .unwrap()
                .contains("\n+three\n")
        );
        assert!(looking.has_staged_changes().await);
        assert_eq!(
            looking.staged_files().await.as_deref(),
            Some("M\tnotes.txt\n")
        );
    }

    #[tokio::test]
    async fn a_diff_is_limited_to_the_paths_given() {
        let repo = repository();
        fs::create_dir(repo.path().join("src")).unwrap();
        fs::write(repo.path().join("src/lib.rs"), "fn a() {}\n").unwrap();
        git(repo.path(), &["add", "src/lib.rs"]);
        git(repo.path(), &["commit", "--quiet", "-m", "second"]);
        fs::write(repo.path().join("src/lib.rs"), "fn b() {}\n").unwrap();
        fs::write(repo.path().join("notes.txt"), "changed\n").unwrap();

        let looking = looking_at(repo.path()).await;
        let limited = looking.diff(false, &[PathBuf::from("src")]).await.unwrap();
        assert!(limited.contains("src/lib.rs"));
        assert!(!limited.contains("notes.txt"));
    }

    #[tokio::test]
    async fn colour_and_tools_of_the_configuration_stay_out_of_the_diff() {
        let repo = repository();
        git(repo.path(), &["config", "color.ui", "always"]);
        git(repo.path(), &["config", "diff.external", "echo EXTERNAL"]);
        fs::write(repo.path().join("notes.txt"), "one\n").unwrap();
        let diff = looking_at(repo.path())
            .await
            .diff(false, &[])
            .await
            .unwrap();
        assert!(diff.starts_with("diff --git a/notes.txt"), "{diff}");
        assert!(!diff.contains('\u{1b}'), "{diff}");
        assert!(!diff.contains("EXTERNAL"), "{diff}");
    }

    #[tokio::test]
    async fn what_git_says_about_a_failure_is_the_error_and_not_the_diff() {
        let repo = repository();
        let outside = tempfile::tempdir().unwrap();
        let failed = looking_at(repo.path())
            .await
            .diff(false, &[outside.path().to_path_buf()])
            .await
            .unwrap_err()
            .to_string();
        assert!(failed.starts_with("git diff failed: "), "{failed}");
        assert!(failed.contains("outside repository"), "{failed}");
    }

    #[tokio::test]
    async fn looking_does_not_touch_the_index() {
        let repo = repository();
        let index = repo.path().join(".git/index");
        // A file whose time differs from the one the index recorded makes a
        // plain `git diff` rewrite the index to remember the comparison.
        let later = fs::metadata(&index).unwrap().modified().unwrap() + Duration::from_secs(5);
        fs::File::options()
            .write(true)
            .open(repo.path().join("notes.txt"))
            .unwrap()
            .set_modified(later)
            .unwrap();
        let state = || {
            assert!(!repo.path().join(".git/index.lock").exists());
            (
                fs::read(&index).unwrap(),
                fs::metadata(&index).unwrap().modified().unwrap(),
            )
        };

        let looking = looking_at(repo.path()).await;
        let before = state();
        assert_eq!(
            looking.diff(false, &[]).await.unwrap(),
            "",
            "a file that only looks touched is not in the diff"
        );
        looking.has_staged_changes().await;
        assert_eq!(state(), before);

        // Beside a file that did change, the untouched one still is not.
        fs::write(repo.path().join("more.txt"), "a\n").unwrap();
        git(repo.path(), &["add", "--intent-to-add", "more.txt"]);
        let before = state();
        let diff = looking.diff(false, &[]).await.unwrap();
        assert!(
            diff.starts_with("diff --git a/more.txt b/more.txt\n"),
            "{diff}"
        );
        assert!(!diff.contains("notes.txt"), "{diff}");
        assert_eq!(state(), before);
    }

    #[test]
    fn an_entry_of_its_header_alone_is_no_change() {
        let touched = "diff --git a/touched.txt b/touched.txt\n";
        let moved = "diff --git a/old.txt b/new.txt\nsimilarity index 100%\n\
                     rename from old.txt\nrename to new.txt\n";
        let edited = "diff --git a/a.txt b/a.txt\nindex 1..2 100644\n--- a/a.txt\n+++ b/a.txt\n\
                      @@ -1 +1 @@\n-diff --git a/x b/x\n+ diff --git\n";
        assert_eq!(changed_only(touched), "");
        assert_eq!(
            changed_only(&format!("{touched}{moved}{touched}{edited}{touched}")),
            format!("{moved}{edited}")
        );
        assert_eq!(changed_only(""), "");
    }

    /// Gives `file` below `dir` a later modification time, so that git has
    /// to read it to tell whether it changed.
    fn touch(dir: &Path, file: &str) {
        let later = std::time::SystemTime::now() + Duration::from_secs(5);
        fs::File::options()
            .write(true)
            .open(dir.join(file))
            .unwrap()
            .set_modified(later)
            .unwrap();
    }

    #[tokio::test]
    async fn no_filter_the_configuration_defines_is_run() {
        let repo = repository();
        let dir = repo.path();
        fs::write(dir.join(".gitattributes"), "*.txt filter=planted\n").unwrap();
        // git runs a filter in the top of the work tree.
        git(
            dir,
            &["config", "filter.planted.clean", "echo ran >ran; cat"],
        );
        git(dir, &["config", "filter.planted.required", "true"]);
        git(dir, &["config", "filter.other.process", "echo ran >ran"]);
        fs::write(dir.join("notes.txt"), "one\ntwo\nthree\n").unwrap();
        touch(dir, "notes.txt");

        let looking = looking_at(dir).await;
        let diff = looking.diff(false, &[]).await.unwrap();
        assert!(diff.contains("\n+three\n"), "{diff}");
        looking.diff(true, &[]).await.unwrap();
        looking.has_staged_changes().await;
        assert!(!dir.join("ran").exists(), "a filter ran");

        // The same diff without the switches runs it.
        git(dir, &["diff"]);
        assert!(dir.join("ran").exists());
    }

    #[tokio::test]
    async fn a_filter_whose_name_cannot_be_switched_off_is_refused() {
        let repo = repository();
        git(
            repo.path(),
            &["config", "filter.a=b.clean", "echo ran >ran; cat"],
        );
        let refused = refused(repo.path()).await;
        assert_eq!(
            refused,
            "the git configuration defines a filter named `a=b`, which cannot be switched off"
        );
    }

    #[tokio::test]
    async fn a_missing_object_is_not_fetched_from_a_remote() {
        let repo = repository();
        let dir = repo.path();
        fs::write(dir.join("notes.txt"), "one\ntwo\nthree\n").unwrap();
        git(dir, &["add", "notes.txt"]);
        let blob = git(dir, &["rev-parse", ":notes.txt"]);
        let blob = blob.trim();
        fs::remove_file(dir.join(".git/objects").join(&blob[..2]).join(&blob[2..])).unwrap();
        // A partial clone, whose missing objects git fetches on demand.
        for (key, value) in [
            ("core.repositoryformatversion", "1"),
            ("extensions.partialClone", "origin"),
            ("remote.origin.promisor", "true"),
            ("remote.origin.url", "ssh://example.invalid/x"),
            ("core.sshCommand", "echo ran >ran; false"),
        ] {
            git(dir, &["config", key, value]);
        }

        let looking = looking_at(dir).await;
        let _ = looking.diff(true, &[]).await;
        assert!(!dir.join("ran").exists(), "git started the fetch");

        // Without the switches, git starts it.
        let _ = Program::new("git")
            .args(["diff", "--staged"])
            .current_dir(dir)
            .output_blocking();
        assert!(dir.join("ran").exists());
    }

    #[tokio::test]
    async fn a_submodule_is_not_looked_into() {
        let sub = repository();
        fs::write(sub.path().join(".gitattributes"), "*.txt filter=planted\n").unwrap();
        git(sub.path(), &["add", ".gitattributes"]);
        git(sub.path(), &["commit", "--quiet", "-m", "attributes"]);
        let repo = repository();
        let dir = repo.path();
        let source = sub.path().to_str().unwrap();
        git(
            dir,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "--quiet",
                "add",
                source,
                "sub",
            ],
        );
        git(dir, &["commit", "--quiet", "-m", "submodule"]);
        let inner = dir.join("sub");
        git(
            &inner,
            &["config", "filter.planted.clean", "echo ran >ran; cat"],
        );
        // Only the submodule's work tree looks touched.
        touch(&inner, "notes.txt");
        fs::write(dir.join("notes.txt"), "changed\n").unwrap();

        let diff = looking_at(dir).await.diff(false, &[]).await.unwrap();
        assert!(diff.contains("+changed"), "{diff}");
        assert!(!inner.join("ran").exists(), "the submodule's filter ran");

        git(dir, &["diff"]);
        assert!(inner.join("ran").exists());
    }
}
