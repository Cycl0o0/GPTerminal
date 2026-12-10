//! git, asked about a repository without starting any program the
//! repository's configuration names.
//!
//! A configuration can name programs for git to start while it only looks,
//! and a directory unpacked from an archive or a clone of someone else's
//! brings that configuration with it. Each is switched off here: the file
//! system monitor; every filter driver the configuration defines (a `clean`
//! filter runs on each work-tree file that looks touched, which after an
//! archive is unpacked is every file); and the fetch of a missing object
//! from a partial clone's remote, which starts `ssh` or whatever
//! `core.sshCommand` says. Three more are for the caller to refuse in the
//! arguments of the query that would start them: external diff tools
//! (`--no-ext-diff`), text conversions (`--no-textconv`) and the look into
//! each submodule's work tree (`--ignore-submodules=dirty`), which is a
//! second git under that submodule's own configuration.
//!
//! Looking does not write either. git takes no optional lock, so `status`
//! does not refresh the index, and `diff.autoRefreshIndex` is off, because
//! `git diff` refreshes it regardless of the locks.
//!
//! The price is paid by repositories whose files a filter converts
//! (git-crypt, nbstripout, Git LFS): a touched file is compared as it is on
//! disk.

use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::process::{Output, ProcessError, Program};

/// git for looking at the repository a directory lies in.
#[derive(Debug, Clone)]
pub struct LookingGit {
    dir: PathBuf,
    timeout: Duration,
    cancel: CancellationToken,
    /// The filter drivers the configuration defines, each switched off.
    filters: Vec<String>,
}

/// Why the filter drivers to switch off could not be known. git is not to
/// be asked anything else then.
#[derive(Debug, thiserror::Error)]
pub enum FilterError {
    #[error(transparent)]
    Process(#[from] ProcessError),
    /// git would not list its configuration; what it printed says why.
    #[error("git config failed")]
    Unlisted(Box<Output>),
    /// A list with its middle left out would leave filters running.
    #[error("the git configuration defines too many filters to read")]
    TooMany,
    /// Read lossily, the name would be switched off under another name and
    /// keep running.
    #[error(
        "the git configuration defines a filter whose name is not UTF-8, which cannot be \
         switched off"
    )]
    NotUtf8,
    /// git splits `-c filter.<name>.clean=` at its first `=`.
    #[error("the git configuration defines a filter named `{0}`, which cannot be switched off")]
    Unnamable(String),
}

impl LookingGit {
    /// git in `dir`, once the filter drivers of the configuration git reads
    /// there, whichever file defines them, are known. Each call is ended
    /// after `timeout` or when `cancel` fires.
    pub async fn open(
        dir: &Path,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<LookingGit, FilterError> {
        let mut git = LookingGit {
            dir: dir.to_owned(),
            timeout,
            cancel,
            filters: Vec::new(),
        };
        let asked = git
            .command()
            .args([
                "config",
                "--null",
                "--name-only",
                "--get-regexp",
                r"^filter\.",
            ])
            .output()
            .await?;
        // Status 1 is git's way of saying that nothing matched.
        if !asked.success() && !(asked.code == Some(1) && asked.stdout.is_empty()) {
            return Err(FilterError::Unlisted(Box::new(asked)));
        }
        if asked.truncated {
            return Err(FilterError::TooMany);
        }
        let keys = std::str::from_utf8(&asked.stdout).map_err(|_| FilterError::NotUtf8)?;
        git.filters = driver_names(keys)?;
        Ok(git)
    }

    /// git with every switch, run in the directory, waiting for its
    /// arguments.
    pub fn command(&self) -> Program {
        let mut git = Program::new("git")
            .args(["-c", "core.fsmonitor=false"])
            .args(["-c", "diff.autoRefreshIndex=false"])
            // A lazy fetch: refused by git from 2.45 on, and by every git
            // for want of a transport.
            .args(["-c", "protocol.allow=never"])
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .current_dir(&self.dir)
            .timeout(self.timeout)
            .cancel(self.cancel.clone());
        // An empty command is no filter; `required` would make git fail
        // without one.
        for name in &self.filters {
            git = git.args(["-c", &format!("filter.{name}.clean=")]);
            git = git.args(["-c", &format!("filter.{name}.process=")]);
            git = git.args(["-c", &format!("filter.{name}.required=false")]);
        }
        git
    }
}

/// The driver names in a NUL-separated list of `filter.<name>.<key>`
/// configuration keys, each once.
fn driver_names(keys: &str) -> Result<Vec<String>, FilterError> {
    let mut names: Vec<String> = Vec::new();
    for key in keys.split('\0') {
        // A key with no name between `filter.` and the last dot is a
        // variable of the section itself, which defines no driver.
        let Some((name, _)) = key
            .strip_prefix("filter.")
            .and_then(|rest| rest.rsplit_once('.'))
        else {
            continue;
        };
        if name.contains('=') {
            return Err(FilterError::Unnamable(name.to_owned()));
        }
        if !names.iter().any(|known| known == name) {
            names.push(name.to_owned());
        }
    }
    Ok(names)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    /// Runs git in `dir` without the configuration of the machine and the
    /// user.
    fn git(dir: &Path, args: &[&str]) -> Output {
        let ran = Program::new("git")
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", dir.join("no-such-gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output_blocking()
            .expect("git runs");
        assert!(ran.success(), "git {args:?}: {}", ran.stderr_text());
        ran
    }

    async fn open(dir: &Path) -> Result<LookingGit, FilterError> {
        LookingGit::open(dir, Duration::from_secs(30), CancellationToken::new()).await
    }

    /// A repository whose `notes.txt` goes through a `clean` filter that
    /// leaves a file named `ran` behind, and looks touched to git.
    fn planted() -> tempfile::TempDir {
        let repo = tempfile::tempdir().unwrap();
        let dir = repo.path();
        git(dir, &["init", "--quiet"]);
        fs::write(dir.join("notes.txt"), "one\n").unwrap();
        git(dir, &["add", "notes.txt"]);
        git(dir, &["commit", "--quiet", "-m", "first"]);
        fs::write(dir.join(".gitattributes"), "*.txt filter=planted\n").unwrap();
        git(
            dir,
            &["config", "filter.planted.clean", "echo ran >ran; cat"],
        );
        git(dir, &["config", "filter.planted.required", "true"]);
        git(dir, &["config", "filter.other.process", "echo ran >ran"]);
        let later = std::time::SystemTime::now() + Duration::from_secs(5);
        fs::File::options()
            .write(true)
            .open(dir.join("notes.txt"))
            .unwrap()
            .set_modified(later)
            .unwrap();
        repo
    }

    #[tokio::test]
    async fn status_runs_no_filter_the_configuration_defines() {
        let repo = planted();
        let dir = repo.path();

        let looking = open(dir).await.unwrap();
        // The machine's own configuration can define filters too (git-lfs
        // does on many systems); the repository's must be among those read.
        for name in ["planted", "other"] {
            assert!(
                looking.filters.iter().any(|filter| filter == name),
                "{:?}",
                looking.filters
            );
        }
        let status = looking
            .command()
            .args(["status", "--short", "--ignore-submodules=dirty"])
            .output()
            .await
            .unwrap();
        assert!(status.success(), "{}", status.stderr_text());
        assert!(!dir.join("ran").exists(), "a filter ran");

        // The same status without the switches runs it.
        git(dir, &["status", "--short"]);
        assert!(dir.join("ran").exists());
    }

    #[tokio::test]
    async fn every_switch_is_given_and_git_config_only_lists() {
        let repo = planted();
        let command = format!("{:?}", open(repo.path()).await.unwrap().command());
        for switch in [
            "core.fsmonitor=false",
            "diff.autoRefreshIndex=false",
            "protocol.allow=never",
            "filter.planted.clean=",
            "filter.planted.process=",
            "filter.planted.required=false",
            "filter.other.clean=",
        ] {
            assert!(command.contains(switch), "{command} lacks {switch}");
        }
        // `git config` changes a repository unless it is asked to list.
        let source = include_str!("git.rs").split("#[cfg(test)]").next().unwrap();
        assert_eq!(source.matches("\"config\",").count(), 1);
        let config = &source[source.find("\"config\",").unwrap()..];
        assert!(config[..config.find(']').unwrap()].contains("\"--get-regexp\""));
    }

    #[tokio::test]
    async fn a_filter_whose_name_cannot_be_switched_off_is_refused() {
        let repo = planted();
        git(
            repo.path(),
            &["config", "filter.a=b.clean", "echo ran >ran; cat"],
        );
        let refused = open(repo.path()).await.unwrap_err();
        assert!(matches!(&refused, FilterError::Unnamable(name) if name == "a=b"));
    }

    #[test]
    fn a_driver_is_named_once_by_what_lies_between_its_section_and_its_key() {
        assert_eq!(
            driver_names("filter.lfs.clean\0filter.lfs.process\0filter.a.b.smudge\0filter.x\0")
                .unwrap(),
            ["lfs", "a.b"]
        );
        assert!(driver_names("").unwrap().is_empty());
    }
}
