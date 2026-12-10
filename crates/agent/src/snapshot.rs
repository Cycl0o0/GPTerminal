//! What the files the assistant writes held before and after, so that
//! `/undo` can put them back without losing anything done to them since.
//!
//! A write that has been made is recorded in the user turn it happened in:
//! what the file held before the turn first wrote it, and what the turn's
//! last write left there. Undoing a turn restores every file it changed to
//! what it was when the turn began, but only while each of them still
//! holds what the assistant wrote. Once one has been edited, deleted or
//! replaced, restoring the turn would throw that change away, so nothing
//! is restored. Git is not involved: the working tree, the index and the
//! history are left alone.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use gpterminal_core::fsutil::{self, Access};

/// Turns whose files are kept. Older ones are dropped, so a long session
/// does not hold every version of every file it ever wrote.
const KEPT_TURNS: usize = 50;

/// A file the assistant wrote in a turn.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Written {
    path: PathBuf,
    /// What it held before the turn first wrote it; `None` when it did not
    /// exist.
    before: Option<Vec<u8>>,
    /// What the turn's last write of it left there.
    after: Vec<u8>,
}

/// What one turn wrote.
#[derive(Debug, Default)]
struct Turn {
    /// In the order the files were first written.
    files: Vec<Written>,
    /// Files an undo put back before it failed on another one. They are
    /// not restored a second time, and are named once the rest is undone.
    restored: Vec<PathBuf>,
}

/// What an undo came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Undo {
    /// The files put back, in the order the turn first wrote them; none
    /// when no turn wrote any.
    Restored(Vec<PathBuf>),
    /// Nothing was put back: these files of the latest turn no longer hold
    /// what the assistant wrote, and are left as they are. The turn stays
    /// recorded, so the undo can be made once they hold it again.
    Changed(Vec<PathBuf>),
}

/// The files written in a session, grouped by turn, oldest first.
#[derive(Debug, Default)]
pub struct Snapshots {
    turns: Vec<Turn>,
}

impl Snapshots {
    pub fn new() -> Snapshots {
        Snapshots::default()
    }

    /// Starts a new turn. Writes recorded from here on belong to it.
    pub fn begin_turn(&mut self) {
        if self.turns.last().is_none_or(|turn| !turn.files.is_empty()) {
            self.turns.push(Turn::default());
        }
        if self.turns.len() > KEPT_TURNS {
            self.turns.remove(0);
        }
    }

    /// Records a write of `path` that has been made: `before` is what the
    /// file held until then, `after` what the write put there. Of a file
    /// written more than once in a turn, the first `before` is kept, as
    /// that is the state to return to, and the last `after`. A write that
    /// failed is not to be recorded: there would be nothing to undo, and an
    /// undo that cannot put the file back stops at it.
    pub fn record(&mut self, path: &Path, before: Option<Vec<u8>>, after: Vec<u8>) {
        if self.turns.is_empty() {
            self.turns.push(Turn::default());
        }
        let Some(turn) = self.turns.last_mut() else {
            return;
        };
        match turn.files.iter_mut().find(|file| file.path == path) {
            Some(file) => file.after = after,
            None => turn.files.push(Written {
                path: path.to_path_buf(),
                before,
                after,
            }),
        }
    }

    /// Restores the files of the latest turn that wrote any. A file the
    /// turn created is removed.
    ///
    /// Nothing is restored when a file of the turn no longer holds what the
    /// assistant wrote ([`Undo::Changed`]). When a file cannot be restored
    /// the error names it and the files put back before it; the ones not
    /// yet restored stay recorded, and the call that finishes the turn
    /// returns every path of it.
    pub fn undo_last_turn(&mut self) -> io::Result<Undo> {
        while self.turns.last().is_some_and(|turn| turn.files.is_empty()) {
            self.turns.pop();
        }
        let Some(turn) = self.turns.last() else {
            return Ok(Undo::Restored(Vec::new()));
        };
        let mut changed = Vec::new();
        for file in &turn.files {
            let holds = holds(&file.path, &file.after).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!(
                        "cannot read {} to see whether it changed: {error}",
                        file.path.display()
                    ),
                )
            })?;
            if !holds {
                changed.push(file.path.clone());
            }
        }
        if !changed.is_empty() {
            return Ok(Undo::Changed(changed));
        }

        let Some(mut turn) = self.turns.pop() else {
            return Ok(Undo::Restored(Vec::new()));
        };
        while let Some(file) = turn.files.pop() {
            if let Err(error) = restore(&file) {
                let mut message = format!("cannot restore {}: {error}", file.path.display());
                if !turn.restored.is_empty() {
                    let restored: Vec<_> = turn
                        .restored
                        .iter()
                        .rev()
                        .map(|path| path.display().to_string())
                        .collect();
                    message.push_str(&format!("; restored so far: {}", restored.join(", ")));
                }
                let kind = error.kind();
                turn.files.push(file);
                self.turns.push(turn);
                return Err(io::Error::new(kind, message));
            }
            if !turn.restored.contains(&file.path) {
                turn.restored.push(file.path);
            }
        }
        turn.restored.reverse();
        Ok(Undo::Restored(turn.restored))
    }
}

/// Whether `path` is a regular file holding `content`. A link or a
/// directory that took the file's place does not hold it, whatever it
/// leads to.
fn holds(path: &Path, content: &[u8]) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
        Ok(meta) if !meta.is_file() || meta.len() != content.len() as u64 => Ok(false),
        Ok(_) => Ok(fs::read(path)? == content),
    }
}

fn restore(file: &Written) -> io::Result<()> {
    match &file.before {
        // The path was free of links when the file was written. One that
        // has appeared at its end since is replaced, not written through.
        Some(content) => fsutil::replace_atomic(&file.path, content, Access::Keep),
        None => match fs::remove_file(&file.path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(snapshots: &mut Snapshots, path: &Path, content: &str) {
        let before = fs::read(path).ok();
        fs::write(path, content).unwrap();
        snapshots.record(path, before, content.as_bytes().to_vec());
    }

    fn restored(paths: &[&Path]) -> Undo {
        Undo::Restored(paths.iter().map(|path| path.to_path_buf()).collect())
    }

    #[test]
    fn undo_puts_back_what_a_turn_changed_and_removes_what_it_created() {
        let dir = tempfile::tempdir().unwrap();
        let (kept, created) = (dir.path().join("kept.txt"), dir.path().join("new.txt"));
        fs::write(&kept, "original").unwrap();

        let mut snapshots = Snapshots::new();
        snapshots.begin_turn();
        write(&mut snapshots, &kept, "changed");
        write(&mut snapshots, &created, "brand new");

        assert_eq!(
            snapshots.undo_last_turn().unwrap(),
            restored(&[&kept, &created])
        );
        assert_eq!(fs::read_to_string(&kept).unwrap(), "original");
        assert!(!created.exists());
        assert_eq!(snapshots.undo_last_turn().unwrap(), restored(&[]));
    }

    #[test]
    fn a_file_written_twice_in_a_turn_goes_back_to_what_it_held_before_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        fs::write(&file, "v0").unwrap();

        let mut snapshots = Snapshots::new();
        snapshots.begin_turn();
        write(&mut snapshots, &file, "v1");
        write(&mut snapshots, &file, "v2");

        // The second write is the one the file is compared with: it does not
        // count as a change made since.
        assert_eq!(snapshots.undo_last_turn().unwrap(), restored(&[&file]));
        assert_eq!(fs::read_to_string(&file).unwrap(), "v0");
    }

    #[test]
    fn a_file_edited_after_the_assistant_wrote_it_stops_the_whole_undo() {
        let dir = tempfile::tempdir().unwrap();
        let (untouched, edited) = (dir.path().join("untouched"), dir.path().join("notes.txt"));
        fs::write(&untouched, "original").unwrap();

        let mut snapshots = Snapshots::new();
        snapshots.begin_turn();
        write(&mut snapshots, &untouched, "changed");
        write(&mut snapshots, &edited, "written by the assistant");
        fs::write(&edited, "written by the assistant, then by hand").unwrap();

        let changed = Undo::Changed(vec![edited.clone()]);
        assert_eq!(snapshots.undo_last_turn().unwrap(), changed);
        assert_eq!(
            fs::read_to_string(&edited).unwrap(),
            "written by the assistant, then by hand"
        );
        assert_eq!(fs::read_to_string(&untouched).unwrap(), "changed");

        // The turn is still there: asked again, the answer is the same, and
        // once the file holds what the assistant wrote it can be undone.
        assert_eq!(snapshots.undo_last_turn().unwrap(), changed);
        fs::write(&edited, "written by the assistant").unwrap();
        assert_eq!(
            snapshots.undo_last_turn().unwrap(),
            restored(&[&untouched, &edited])
        );
        assert_eq!(fs::read_to_string(&untouched).unwrap(), "original");
        assert!(!edited.exists());
    }

    #[test]
    fn a_file_deleted_after_the_assistant_wrote_it_stops_the_whole_undo() {
        let dir = tempfile::tempdir().unwrap();
        let (kept, deleted) = (dir.path().join("kept"), dir.path().join("deleted"));
        fs::write(&kept, "original").unwrap();
        fs::write(&deleted, "original").unwrap();

        let mut snapshots = Snapshots::new();
        snapshots.begin_turn();
        write(&mut snapshots, &kept, "changed");
        write(&mut snapshots, &deleted, "changed");
        fs::remove_file(&deleted).unwrap();

        assert_eq!(
            snapshots.undo_last_turn().unwrap(),
            Undo::Changed(vec![deleted.clone()])
        );
        assert!(!deleted.exists());
        assert_eq!(fs::read_to_string(&kept).unwrap(), "changed");
    }

    #[test]
    fn every_file_that_changed_since_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let files = ["a", "b", "c"].map(|name| dir.path().join(name));

        let mut snapshots = Snapshots::new();
        snapshots.begin_turn();
        for file in &files {
            write(&mut snapshots, file, "written");
        }
        fs::write(&files[0], "edited").unwrap();
        fs::remove_file(&files[2]).unwrap();

        assert_eq!(
            snapshots.undo_last_turn().unwrap(),
            Undo::Changed(vec![files[0].clone(), files[2].clone()])
        );
        assert_eq!(fs::read_to_string(&files[1]).unwrap(), "written");
    }

    #[test]
    fn an_edit_made_between_two_turns_is_not_undone_with_the_earlier_one() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");

        let mut snapshots = Snapshots::new();
        snapshots.begin_turn();
        write(&mut snapshots, &file, "first turn");
        fs::write(&file, "edited by hand").unwrap();
        snapshots.begin_turn();
        write(&mut snapshots, &file, "second turn");

        assert_eq!(snapshots.undo_last_turn().unwrap(), restored(&[&file]));
        assert_eq!(fs::read_to_string(&file).unwrap(), "edited by hand");
        assert_eq!(
            snapshots.undo_last_turn().unwrap(),
            Undo::Changed(vec![file.clone()])
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), "edited by hand");
    }

    #[test]
    fn each_undo_goes_back_one_turn_and_skips_turns_that_wrote_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        fs::write(&file, "v0").unwrap();

        let mut snapshots = Snapshots::new();
        snapshots.begin_turn();
        write(&mut snapshots, &file, "v1");
        snapshots.begin_turn();
        write(&mut snapshots, &file, "v2");
        snapshots.begin_turn();
        snapshots.begin_turn();

        snapshots.undo_last_turn().unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "v1");
        snapshots.undo_last_turn().unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "v0");
    }

    #[test]
    fn a_write_before_any_turn_was_begun_can_still_be_undone() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        let mut snapshots = Snapshots::new();
        write(&mut snapshots, &file, "text");
        assert_eq!(snapshots.undo_last_turn().unwrap(), restored(&[&file]));
        assert!(!file.exists());
    }

    // Making a symbolic link needs a privilege on Windows that a test run
    // does not have.
    #[cfg(unix)]
    #[test]
    fn a_link_that_took_a_files_place_is_a_change_and_its_target_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let (changed, created) = (dir.path().join("changed"), dir.path().join("created"));
        let victim = dir.path().join("victim");
        fs::write(&changed, "original").unwrap();
        // It holds what the assistant wrote, so that only the link tells
        // the two apart.
        fs::write(&victim, "brand new").unwrap();

        let mut snapshots = Snapshots::new();
        snapshots.begin_turn();
        write(&mut snapshots, &changed, "changed");
        write(&mut snapshots, &created, "brand new");
        fs::remove_file(&created).unwrap();
        std::os::unix::fs::symlink(&victim, &created).unwrap();

        assert_eq!(
            snapshots.undo_last_turn().unwrap(),
            Undo::Changed(vec![created.clone()])
        );
        assert!(fs::symlink_metadata(&created).unwrap().is_symlink());
        assert_eq!(fs::read_to_string(&victim).unwrap(), "brand new");
        assert_eq!(fs::read_to_string(&changed).unwrap(), "changed");
    }

    // A directory that takes no new entry stops the restore of a file that
    // has not changed. Windows has no such directory, and the superuser
    // writes in one all the same.
    #[cfg(unix)]
    fn lock(dir: &Path) -> bool {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();
        fs::write(dir.join("probe"), "").is_err()
    }

    #[cfg(unix)]
    fn unlock(dir: &Path) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
        let _ = fs::remove_file(dir.join("probe"));
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_restore_keeps_the_files_for_another_try() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        let blocked = sub.join("f");
        fs::create_dir(&sub).unwrap();
        fs::write(&blocked, "original").unwrap();

        let mut snapshots = Snapshots::new();
        snapshots.begin_turn();
        write(&mut snapshots, &blocked, "changed");
        if !lock(&sub) {
            unlock(&sub);
            return;
        }
        let failed = snapshots.undo_last_turn();
        unlock(&sub);
        assert!(failed.is_err(), "{failed:?}");
        assert_eq!(fs::read_to_string(&blocked).unwrap(), "changed");

        assert_eq!(snapshots.undo_last_turn().unwrap(), restored(&[&blocked]));
        assert_eq!(fs::read_to_string(&blocked).unwrap(), "original");
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_undo_names_the_file_and_what_was_restored_and_the_retry_returns_all() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        let first = sub.join("first.txt");
        let (second, third) = (dir.path().join("second.txt"), dir.path().join("third.txt"));
        fs::create_dir(&sub).unwrap();
        for file in [&first, &second, &third] {
            fs::write(file, "original").unwrap();
        }

        let mut snapshots = Snapshots::new();
        snapshots.begin_turn();
        for file in [&first, &second, &third] {
            write(&mut snapshots, file, "changed");
        }
        if !lock(&sub) {
            unlock(&sub);
            return;
        }
        let failed = snapshots.undo_last_turn();
        unlock(&sub);

        let error = failed.unwrap_err().to_string();
        assert!(
            error.starts_with(&format!("cannot restore {}: ", first.display())),
            "{error}"
        );
        assert!(
            error.ends_with(&format!(
                "; restored so far: {}, {}",
                second.display(),
                third.display()
            )),
            "{error}"
        );
        assert_eq!(fs::read_to_string(&second).unwrap(), "original");

        // What the user does to a restored file before trying again stays,
        // and does not stop the rest of the undo.
        fs::write(&second, "edited by the user").unwrap();
        assert_eq!(
            snapshots.undo_last_turn().unwrap(),
            restored(&[&first, &second, &third])
        );
        assert_eq!(fs::read_to_string(&first).unwrap(), "original");
        assert_eq!(fs::read_to_string(&second).unwrap(), "edited by the user");
    }

    #[test]
    fn only_the_most_recent_turns_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        fs::write(&file, "0").unwrap();

        let mut snapshots = Snapshots::new();
        for version in 1..=KEPT_TURNS + 5 {
            snapshots.begin_turn();
            write(&mut snapshots, &file, &version.to_string());
        }
        let mut undone = 0;
        while snapshots.undo_last_turn().unwrap() != restored(&[]) {
            undone += 1;
        }
        assert_eq!(undone, KEPT_TURNS);
        assert_eq!(fs::read_to_string(&file).unwrap(), "5");
    }
}
