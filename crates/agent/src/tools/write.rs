//! `write_file` and `edit_file`.
//!
//! A write is checked against everything that could make it a surprise
//! before the user is asked: the path lies in the workspace after links are
//! followed, the new content does not put the redaction mask where a secret
//! is, and paths whose content gets executed are asked about even in modes
//! that write unasked. After the answer the path is followed and the file
//! read once more, so a link or a change that appeared meanwhile is not
//! written through or over; the file is replaced in one step that follows
//! no link at the path's end, and what it held is kept for `/undo`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use gpterminal_core::fsutil::{self, Access};
use gpterminal_core::redact::{MASK, adds_mask};
use gpterminal_exec::{Workspace, sensitive_path};
use serde::Deserialize;
use serde_json::Value;

use super::{Call, Flow, Reply, Tools, blocking, capped, lock, parse};
use crate::approval::{Action, ApprovalRequest, FileWriteRequest};
use crate::snapshot::Snapshots;

/// The largest existing file these tools change. A diff of something larger
/// would hold up the approval and say nothing a person can read.
const MAX_EDITABLE_BYTES: u64 = 10 * 1024 * 1024;

const PLAN_NOTICE: &str = "File not written: plan mode is read-only. Describe the change in your \
                           plan; it will apply after the plan is approved.";

#[derive(Deserialize)]
struct WriteArgs {
    path: String,
    content: String,
}

#[derive(Deserialize)]
struct EditArgs {
    path: String,
    edits: Vec<Edit>,
}

#[derive(Deserialize)]
struct Edit {
    old_text: String,
    new_text: String,
}

impl Tools {
    pub(super) async fn write_file(&self, arguments: Value, call: &mut Call<'_>) -> Flow {
        self.require_writable("write_file")?;
        let args: WriteArgs = parse(arguments)?;
        let path = self.target(&args.path)?;
        let before = self.existing(&path).await?;
        if before.as_deref() == Some(args.content.as_str()) {
            return Ok(Reply::ok("No changes required."));
        }
        let shown = path.display().to_string();
        self.change(call, path, before, args.content, |diff| {
            format!("Wrote file: {shown}\nDiff:\n{diff}")
        })
        .await
    }

    pub(super) async fn edit_file(&self, arguments: Value, call: &mut Call<'_>) -> Flow {
        self.require_writable("edit_file")?;
        let args: EditArgs = parse(arguments)?;
        if args.edits.is_empty() {
            return Err(Reply::error("no edits provided"));
        }
        let path = self.target(&args.path)?;
        let Some(before) = self.existing(&path).await? else {
            return Err(Reply::error(format!(
                "read file: {} does not exist",
                path.display()
            )));
        };
        let after = apply_edits(&before, &args.edits).map_err(Reply::error)?;
        if after == before {
            return Ok(Reply::ok("No changes required."));
        }
        let (shown, count) = (path.display().to_string(), args.edits.len());
        self.change(call, path, Some(before), after, |diff| {
            format!("Edited file: {shown} ({count} edit(s) applied)\nDiff:\n{diff}")
        })
        .await
    }

    fn target(&self, path: &str) -> Result<PathBuf, Reply> {
        if path.trim().is_empty() {
            return Err(Reply::error("path cannot be empty"));
        }
        self.resolve(path)
    }

    async fn existing(&self, path: &Path) -> Result<Option<String>, Reply> {
        let path = path.to_path_buf();
        blocking(move || existing(&path))
            .await?
            .map_err(Reply::error)
    }

    /// Takes a change from the mask check to the file on disk.
    async fn change(
        &self,
        call: &mut Call<'_>,
        path: PathBuf,
        before: Option<String>,
        after: String,
        report: impl FnOnce(&str) -> String + Send,
    ) -> Flow {
        if adds_mask(before.as_deref().unwrap_or_default(), &after) {
            return Err(Reply::error(format!(
                "the new content contains {MASK}, which stands for a secret that was hidden \
                 from you; writing it would replace the real value. Leave that value out of \
                 the change (edit the text around it with edit_file), or ask the user to make \
                 this change"
            )));
        }
        if before.is_some() {
            let path = path.clone();
            blocking(move || refuse_read_only(&path))
                .await?
                .map_err(Reply::error)?;
        }
        let relative = path
            .strip_prefix(self.workspace.root())
            .unwrap_or(&path)
            .to_path_buf();
        let diff = gpterminal_core::diff::unified(&relative, before.as_deref(), Some(&after));
        let sensitive = sensitive_path(&path);
        self.permit(
            call,
            Action::FileWrite {
                sensitive: sensitive.is_some(),
            },
            PLAN_NOTICE,
            "Write rejected by user.",
            || {
                ApprovalRequest::FileWrite(FileWriteRequest {
                    path: relative.clone(),
                    before: before.clone(),
                    after: after.clone(),
                    diff: diff.clone(),
                    sensitive,
                })
            },
        )
        .await?;

        let workspace = self.workspace.clone();
        let snapshots = Arc::clone(&self.snapshots);
        blocking(move || commit(&workspace, &path, before, &after, &snapshots))
            .await?
            .map_err(Reply::error)?;
        Ok(Reply::ok(capped(report(&diff))))
    }
}

/// The text of the file at `path`; `None` when there is no such file.
///
/// `path` has been resolved and holds no link. One found at its end was put
/// there since and is not followed: it is not a regular file.
fn existing(path: &Path) -> Result<Option<String>, String> {
    let shown = path.display();
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("stat file: {error}")),
        Ok(meta) if meta.is_dir() => Err(format!("{shown} is a directory")),
        // Reading a named pipe would wait for a writer; a device is not
        // something to replace with a file.
        Ok(meta) if !meta.is_file() => Err(format!("{shown} is not a regular file")),
        Ok(meta) if meta.len() > MAX_EDITABLE_BYTES => Err(format!(
            "{shown} is {} bytes, more than chat tools change ({MAX_EDITABLE_BYTES})",
            meta.len()
        )),
        Ok(_) => {
            let bytes = fs::read(path).map_err(|error| format!("read file: {error}"))?;
            if bytes.contains(&0) {
                return Err(format!("{shown} appears to be a binary file"));
            }
            String::from_utf8(bytes)
                .map(Some)
                .map_err(|_| format!("{shown} is not UTF-8 text"))
        }
    }
}

/// Applies the edits in order, each to the result of the one before. An
/// edit whose text is missing or not unique fails the whole call.
fn apply_edits(content: &str, edits: &[Edit]) -> Result<String, String> {
    let mut text = content.to_owned();
    for (index, edit) in edits.iter().enumerate() {
        let number = index + 1;
        if edit.old_text.is_empty() {
            // Nothing to find: only an empty file can be filled this way.
            if !text.is_empty() {
                return Err(format!("edit {number}: old_text cannot be empty"));
            }
            text.clone_from(&edit.new_text);
            continue;
        }
        match text.matches(&edit.old_text).count() {
            0 if edit.old_text.contains(MASK) => {
                return Err(format!(
                    "edit {number}: old_text contains {MASK}, which stands for a secret that \
                     was hidden from you and is not what the file holds; match text around it \
                     instead"
                ));
            }
            0 => return Err(format!("edit {number}: old_text not found in file")),
            1 => text = text.replacen(&edit.old_text, &edit.new_text, 1),
            count => {
                return Err(format!(
                    "edit {number}: old_text matches {count} locations (must be unique)"
                ));
            }
        }
    }
    Ok(text)
}

/// Says no to changing a file its owner has write-protected, before the
/// user is asked to approve a write that would then be refused.
fn refuse_read_only(path: &Path) -> Result<(), String> {
    match fs::metadata(path) {
        Ok(meta) if owner_cannot_write(&meta.permissions()) => {
            Err(format!("{} is read-only", path.display()))
        }
        _ => Ok(()),
    }
}

#[cfg(unix)]
fn owner_cannot_write(permissions: &fs::Permissions) -> bool {
    use std::os::unix::fs::PermissionsExt;
    permissions.mode() & 0o200 == 0
}

#[cfg(not(unix))]
fn owner_cannot_write(permissions: &fs::Permissions) -> bool {
    permissions.readonly()
}

/// Replaces the file, provided nothing moved while the user took their time
/// to answer. The path must still lead where it led when the change was
/// shown: a checkout, a build or another program may have put a link where
/// the file or one of its directories was, and the write would follow it
/// out of the workspace. And the file must still hold what the change was
/// made from: an editor may have saved it.
///
/// The snapshot lock is held from the comparison to the write, so of two
/// changes made from the same content one is refused instead of lost. What
/// the file held and what it holds now are recorded only once the write has
/// gone through.
fn commit(
    workspace: &Workspace,
    path: &Path,
    expected: Option<String>,
    after: &str,
    snapshots: &Mutex<Snapshots>,
) -> Result<(), String> {
    let mut snapshots = lock(snapshots);
    let still_there = workspace
        .resolve(workspace.root(), path)
        .is_ok_and(|now| now == path);
    if !still_there {
        return Err(format!(
            "{} no longer leads where it did when this change was prepared: a link has taken \
             the place of the file or of a directory on the way to it; nothing was written",
            path.display()
        ));
    }
    let current = existing(path)?;
    if current != expected {
        return Err(format!(
            "{} changed on disk after it was read for this change; nothing was written. Read \
             it again and redo the change",
            path.display()
        ));
    }
    // Not through a link: one that took the file's place since the two
    // checks above is replaced, and what it points to is not written.
    fsutil::replace_atomic(path, after.as_bytes(), Access::Keep)
        .map_err(|error| format!("write file: {error}"))?;
    snapshots.record(
        path,
        current.map(String::into_bytes),
        after.as_bytes().to_vec(),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(old_text: &str, new_text: &str) -> Edit {
        Edit {
            old_text: old_text.to_owned(),
            new_text: new_text.to_owned(),
        }
    }

    #[test]
    fn edits_apply_in_order_each_to_the_result_of_the_last() {
        let edited = apply_edits(
            "let a = 1;\nlet b = 2;\n",
            &[
                edit("a = 1", "a = 10"),
                edit("a = 10;\nlet b", "a = 10;\nlet c"),
            ],
        );
        assert_eq!(edited.unwrap(), "let a = 10;\nlet c = 2;\n");
    }

    #[test]
    fn an_edit_must_find_its_text_exactly_once() {
        assert_eq!(
            apply_edits("one two", &[edit("three", "3")]).unwrap_err(),
            "edit 1: old_text not found in file"
        );
        assert_eq!(
            apply_edits("x x x", &[edit("x x x", "y x y"), edit("y", "z")]).unwrap_err(),
            "edit 2: old_text matches 2 locations (must be unique)"
        );
    }

    #[test]
    fn empty_old_text_only_fills_an_empty_file() {
        assert_eq!(apply_edits("", &[edit("", "hello\n")]).unwrap(), "hello\n");
        assert_eq!(
            apply_edits("text", &[edit("", "more")]).unwrap_err(),
            "edit 1: old_text cannot be empty"
        );
    }

    #[test]
    fn old_text_that_holds_the_mask_explains_why_it_cannot_match() {
        let error = apply_edits(
            "token = \"sk-live-1234\"\n",
            &[edit(&format!("token = \"{MASK}\""), "token = env()")],
        )
        .unwrap_err();
        assert!(
            error.contains("stands for a secret that was hidden"),
            "{error}"
        );
    }

    // Making a symbolic link needs a privilege on Windows that a test run
    // does not have.
    #[cfg(unix)]
    #[test]
    fn a_link_that_takes_the_files_place_at_any_moment_is_never_written_through() {
        use std::os::unix::fs::symlink;
        use std::sync::atomic::{AtomicBool, Ordering};

        let (inside, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let workspace = Workspace::new(inside.path()).unwrap();
        let path = workspace.root().join("notes.txt");
        // It holds what the file holds, so that the look at the content
        // cannot tell the two apart.
        let victim = outside.path().join("victim.rc");
        fs::write(&victim, "same\n").unwrap();
        fs::write(&path, "same\n").unwrap();
        let snapshots = Mutex::new(Snapshots::new());
        let done = AtomicBool::new(false);

        // No moment can be picked from outside, so another program swaps
        // the file for a link and back for as long as writes are made.
        // Whichever step of a write a swap falls on, the file outside must
        // stay as it is.
        let untouched = std::thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    let _ = fs::remove_file(&path);
                    let _ = symlink(&victim, &path);
                    let _ = fs::remove_file(&path);
                    let _ = fs::write(&path, "same\n");
                }
            });
            let untouched = (0..300).all(|_| {
                let expected = Some("same\n".to_owned());
                let _ = commit(&workspace, &path, expected, "payload\n", &snapshots);
                fs::read_to_string(&victim).is_ok_and(|text| text == "same\n")
            });
            done.store(true, Ordering::Relaxed);
            untouched
        });
        assert!(
            untouched,
            "a write went through the link to the file outside"
        );
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 1);
    }

    #[test]
    fn text_that_is_not_utf8_is_not_edited() {
        let dir = tempfile::tempdir().unwrap();
        let (binary, latin1) = (dir.path().join("bin"), dir.path().join("latin1"));
        fs::write(&binary, b"\x7fELF\0\0").unwrap();
        fs::write(&latin1, b"caf\xE9").unwrap();
        assert!(
            existing(&binary)
                .unwrap_err()
                .ends_with("appears to be a binary file")
        );
        assert!(
            existing(&latin1)
                .unwrap_err()
                .ends_with("is not UTF-8 text")
        );
        assert!(
            existing(dir.path())
                .unwrap_err()
                .ends_with("is a directory")
        );
        assert_eq!(existing(&dir.path().join("missing")), Ok(None));
    }
}
