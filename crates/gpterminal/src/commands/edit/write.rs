//! Putting text a model wrote into a file of the user's, for `edit` and
//! `translate`, and the question that comes before it.
//!
//! The file is read once, when the change is prepared, and a file that
//! changed between the reading and the write is left alone: the user
//! approved a diff against what it held before.
//!
//! A symbolic link at the path is never written through. Its
//! target could lie anywhere, `~/.ssh` included, and a link planted in a
//! cloned project under a name a model is likely to choose would otherwise
//! carry an approved write out of the project. The link itself is replaced
//! by the new file, the file it pointed to stays as it was, and the
//! question says so before anything is written.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use gpterminal_core::Failure;
use gpterminal_core::fsutil::{self, Access};
use gpterminal_ui::Dismissed;
use gpterminal_ui::components::{Answer, ChoicePrompt, Reason, Status};

use crate::commands::read::input::mib;
use crate::context::Ctx;

/// The largest file that is read to be replaced. A diff of something larger
/// says nothing a person can check.
const MAX_REPLACED_BYTES: u64 = 10 * 1024 * 1024;

/// A file that is about to be written, as it was found.
#[derive(Debug)]
pub(in crate::commands) struct Target {
    /// The path as the user named it, for every message.
    pub shown: String,
    /// Where the bytes go: the named path, a link at its end not followed.
    path: PathBuf,
    /// Where a symbolic link at the path points, as the link says it.
    link: Option<PathBuf>,
    /// What the file holds, read through a link; `None` when there is none
    /// yet.
    held: Option<Vec<u8>>,
}

impl Target {
    /// Looks at `path`, which is relative to `dir` unless it has a root.
    pub(in crate::commands) fn find(dir: &Path, path: &Path) -> Result<Target, Failure> {
        let shown = path.display().to_string();
        let path = dir.join(path);
        let link = match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                Some(fs::read_link(&path).map_err(|error| cannot("read", &shown, error))?)
            }
            Ok(_) => None,
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(cannot("read", &shown, error)),
        };
        let meta = match fs::metadata(&path) {
            Ok(meta) => meta,
            // Nothing there, or a link to nothing: the new file takes the
            // name.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Target {
                    shown,
                    path,
                    link,
                    held: None,
                });
            }
            Err(error) => return Err(cannot("read", &shown, error)),
        };
        if meta.is_dir() {
            return Err(Failure::new(format!("{shown} is a directory")));
        }
        // Reading a named pipe would wait for a writer, and a device is not
        // something to replace with a file.
        if !meta.is_file() {
            return Err(Failure::new(format!("{shown} is not a regular file")));
        }
        if meta.len() > MAX_REPLACED_BYTES {
            return Err(Failure::new(format!(
                "{shown} is {}; only files up to {} are replaced",
                mib(meta.len()),
                mib(MAX_REPLACED_BYTES)
            )));
        }
        // Said before a model is asked for a change that could not be
        // written. The write checks again. A link is replaced, so the
        // protection of the file behind it is not in the way.
        if link.is_none() && meta.permissions().readonly() {
            return Err(Failure::new(format!("{shown} is read-only")));
        }
        let held = fs::read(&path).map_err(|error| cannot("read", &shown, error))?;
        Ok(Target {
            shown,
            path,
            link,
            held: Some(held),
        })
    }

    /// The question to ask when the path is a symbolic link: whether the
    /// link may give way to `what`.
    pub(in crate::commands) fn link_question(&self, what: &str) -> Option<String> {
        self.link.as_ref().map(|points_to| {
            format!(
                "{} is a link to {}. Replace the link with {what}?",
                self.shown,
                points_to.display()
            )
        })
    }

    /// `done`, the line that reports the write, with what became of a link.
    pub(in crate::commands) fn reported(&self, done: String) -> String {
        match &self.link {
            Some(points_to) => format!("{done}, in place of the link to {}", points_to.display()),
            None => done,
        }
    }

    /// What the file holds; `None` when it does not exist yet.
    pub(in crate::commands) fn held(&self) -> Option<&[u8]> {
        self.held.as_deref()
    }

    /// Whether both name the same file on disk.
    pub(in crate::commands) fn is(&self, other: &Path) -> bool {
        match (fs::canonicalize(&self.path), fs::canonicalize(other)) {
            (Ok(this), Ok(other)) => this == other,
            _ => false,
        }
    }

    /// Replaces the file with `contents` in one step, keeping its
    /// permissions; a link at the path is replaced, not followed. Nothing is
    /// written when the file is no longer what [`Target::find`] saw.
    pub(in crate::commands) fn write(&self, contents: &[u8]) -> Result<(), Failure> {
        let now = match fs::read(&self.path) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(cannot("read", &self.shown, error)),
        };
        if now != self.held {
            return Err(Failure::new(format!(
                "{} changed while this change was prepared; nothing was written",
                self.shown
            ))
            .with_hint("run the command again to work on the file as it is now"));
        }
        fsutil::replace_atomic(&self.path, contents, Access::Keep)
            .map_err(|error| cannot("write", &self.shown, error))
    }
}

fn cannot(action: &str, shown: &str, error: io::Error) -> Failure {
    Failure::new(format!("cannot {action} {shown}")).with_source(error)
}

/// Asks `prompt`, on a thread that may block.
pub(in crate::commands) async fn ask(ctx: &Ctx, prompt: ChoicePrompt) -> anyhow::Result<Answer> {
    let term = ctx.term.clone();
    Ok(tokio::task::spawn_blocking(move || prompt.ask(&term)).await?)
}

/// What a command ends with when the answer to its question was not yes:
/// `left_as` says what stays as it was, `unasked` how to do the thing
/// without being asked (`write`, `commit`).
///
/// Declining is a failure status, so a script that goes on to use the
/// result stops. Where nobody could be asked it is an error with the way
/// out as its hint: an answer nobody gave must not read as a decision. The
/// prompt's own record, printed above it, says why nobody was asked.
pub(in crate::commands) fn declined(
    ctx: &Ctx,
    answer: &Answer,
    left_as: &str,
    unasked: &str,
) -> anyhow::Result<std::process::ExitCode> {
    if answer.is_interrupt() {
        return Err(Failure::interrupted().into());
    }
    if let Reason::Dismissed(Dismissed::NoTerminal | Dismissed::EndOfInput) = answer.reason {
        return Err(Failure::new(left_as)
            .with_hint(format!("pass `--yes` to {unasked} without being asked"))
            .into());
    }
    ctx.term.err().show(&Status::info(left_as))?;
    Ok(std::process::ExitCode::FAILURE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_is_found_with_what_it_holds_and_a_missing_one_without() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        let existing = Target::find(dir.path(), Path::new("a.txt")).unwrap();
        assert_eq!(existing.shown, "a.txt");
        assert_eq!(existing.held(), Some(&b"one\n"[..]));
        assert!(existing.is(&dir.path().join("a.txt")));

        let new = Target::find(dir.path(), Path::new("sub/new.txt")).unwrap();
        assert_eq!(new.held(), None);
        assert!(!new.is(&dir.path().join("a.txt")));
        new.write(b"made\n").unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("sub/new.txt")).unwrap(),
            "made\n"
        );
    }

    #[test]
    fn what_is_not_a_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("src")).unwrap();
        let refused = Target::find(dir.path(), Path::new("src")).unwrap_err();
        assert_eq!(refused.message(), "src is a directory");
    }

    #[test]
    fn a_file_that_changed_since_it_was_read_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        fs::write(&path, "one\n").unwrap();
        let target = Target::find(dir.path(), Path::new("a.txt")).unwrap();
        fs::write(&path, "edited by hand\n").unwrap();

        let refused = target.write(b"from the model\n").unwrap_err();
        assert_eq!(
            refused.message(),
            "a.txt changed while this change was prepared; nothing was written"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "edited by hand\n");

        let appeared = Target::find(dir.path(), Path::new("b.txt")).unwrap();
        fs::write(dir.path().join("b.txt"), "someone else's\n").unwrap();
        assert!(appeared.write(b"from the model\n").is_err());
        assert_eq!(
            fs::read_to_string(dir.path().join("b.txt")).unwrap(),
            "someone else's\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_replaced_and_the_file_it_points_to_left_alone() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let real = outside.path().join("rc");
        fs::write(&real, "echo one\n").unwrap();
        symlink(&real, dir.path().join("main.go")).unwrap();

        let target = Target::find(dir.path(), Path::new("main.go")).unwrap();
        assert_eq!(target.shown, "main.go");
        assert_eq!(
            target.held(),
            Some(&b"echo one\n"[..]),
            "read through the link"
        );
        assert_eq!(
            target.link_question("the translation"),
            Some(format!(
                "main.go is a link to {}. Replace the link with the translation?",
                real.display()
            ))
        );
        assert_eq!(
            target.reported("wrote main.go".to_owned()),
            format!("wrote main.go, in place of the link to {}", real.display())
        );
        target.write(b"package main\n").unwrap();

        let path = dir.path().join("main.go");
        assert!(
            !fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "package main\n");
        assert_eq!(fs::read_to_string(&real).unwrap(), "echo one\n");

        // A file that is no link is asked about and reported as it is.
        let plain = Target::find(dir.path(), Path::new("main.go")).unwrap();
        assert_eq!(plain.link_question("the translation"), None);
        assert_eq!(plain.reported("wrote main.go".to_owned()), "wrote main.go");
    }

    #[cfg(unix)]
    #[test]
    fn a_link_put_in_the_files_place_is_not_written_through() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let (path, elsewhere) = (dir.path().join("a.txt"), dir.path().join("elsewhere.txt"));
        fs::write(&path, "same\n").unwrap();
        fs::write(&elsewhere, "same\n").unwrap();
        let target = Target::find(dir.path(), Path::new("a.txt")).unwrap();
        // The path now leads to another file with the very same content.
        fs::remove_file(&path).unwrap();
        symlink(&elsewhere, &path).unwrap();

        target.write(b"new\n").unwrap();
        assert_eq!(fs::read_to_string(&elsewhere).unwrap(), "same\n");
        assert_eq!(fs::read_to_string(&path).unwrap(), "new\n");
        assert!(
            !fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_link_gives_way_and_a_read_only_file_is_refused() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("gone");
        symlink(&gone, dir.path().join("dangling")).unwrap();
        let dangling = Target::find(dir.path(), Path::new("dangling")).unwrap();
        assert_eq!(dangling.held(), None);
        assert!(dangling.link_question("the new file").is_some());
        dangling.write(b"new\n").unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("dangling")).unwrap(),
            "new\n"
        );
        assert!(!gone.exists(), "the link's target was not created");

        let locked = dir.path().join("locked.txt");
        fs::write(&locked, "keep\n").unwrap();
        let found = Target::find(dir.path(), Path::new("locked.txt")).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o444)).unwrap();

        // Refused when it is found, before anything is asked of a model.
        let refused = Target::find(dir.path(), Path::new("locked.txt")).unwrap_err();
        assert_eq!(refused.message(), "locked.txt is read-only");
        // And at the write, for a file that was protected since.
        let refused = found.write(b"new\n").unwrap_err();
        assert_eq!(refused.message(), "cannot write locked.txt");
        assert_eq!(refused.causes(), ["the file is read-only"]);
        assert_eq!(fs::read_to_string(&locked).unwrap(), "keep\n");
    }

    #[test]
    fn a_file_too_large_to_check_is_refused_in_mib() {
        let dir = tempfile::tempdir().unwrap();
        let big = fs::File::create(dir.path().join("big.txt")).unwrap();
        big.set_len(MAX_REPLACED_BYTES + 1).unwrap();
        let refused = Target::find(dir.path(), Path::new("big.txt")).unwrap_err();
        assert_eq!(
            refused.message(),
            "big.txt is 10.1 MiB; only files up to 10 MiB are replaced"
        );
    }
}
