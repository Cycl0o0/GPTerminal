//! `/add`: a file of the workspace put before the model.

use std::fs::{self, File};
use std::io::{self, Read as _};
use std::path::Path;

use gpterminal_agent::engine::Engine;
use gpterminal_core::fsutil;
use gpterminal_exec::Workspace;
use gpterminal_ui::components::Status;

use gpterminal_ui::units::counted;

/// How much of a file `/add` puts before the model, as in 3.x.
pub const ADD_LIMIT: usize = 500_000;

/// The bytes that hold [`ADD_LIMIT`] characters in any encoding `/add`
/// reads, with its byte-order mark: no more of a file is read.
const ADD_BYTES: usize = 4 * ADD_LIMIT + 4;

/// What `/add` read of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    /// The file's path from the workspace root.
    pub shown: String,
    /// At most [`ADD_LIMIT`] characters from the start of the file.
    pub text: String,
    /// The file goes on after `text`.
    pub cut: bool,
}

/// Reads the start of the file `path` names in the workspace at
/// `work_dir`. It blocks: a file can be slow, and a front end reads it off
/// the task that serves the keyboard.
pub fn read(work_dir: &Path, path: &str) -> Result<Attachment, String> {
    let workspace = Workspace::new(work_dir).map_err(|error| error.to_string())?;
    let resolved = workspace
        .resolve(work_dir, path)
        .map_err(|error| error.to_string())?;
    let (text, more) =
        read_start(&resolved).map_err(|error| format!("cannot read {path}: {error}"))?;
    let kept = fsutil::head(&text, ADD_LIMIT);
    Ok(Attachment {
        shown: resolved
            .strip_prefix(workspace.root())
            .unwrap_or(&resolved)
            .display()
            .to_string(),
        cut: more || kept.len() < text.len(),
        text: kept.to_owned(),
    })
}

/// Puts what was read before the model, in the words 3.x used, without
/// asking for an answer. Returns what to say.
pub fn attach(engine: &mut Engine, attachment: Attachment) -> Status {
    let Attachment { shown, text, cut } = attachment;
    let (content, added) = if cut {
        (
            format!("{text}\n...[truncated]"),
            format!("added the first {ADD_LIMIT} characters of {shown} to the conversation"),
        )
    } else {
        let lines = counted(text.lines().count(), "line", "lines");
        let added = format!("added {shown} to the conversation ({lines})");
        (text, added)
    };
    engine.attach(
        format!("Here are the full contents of {shown} for reference:\n\n```\n{content}\n```"),
        &format!("[added file {shown}]"),
    );
    Status::success(added)
}

/// The text in the first [`ADD_BYTES`] bytes of a regular file, and whether
/// the file has more.
fn read_start(path: &Path) -> io::Result<(String, bool)> {
    // Looked at before it is opened: opening a named pipe waits for a
    // writer that may never come, and a device has no end.
    let meta = fs::metadata(path)?;
    if !meta.is_file() {
        let what = if meta.is_dir() {
            "it is a directory"
        } else {
            "it is not a regular file"
        };
        return Err(io::Error::new(io::ErrorKind::InvalidInput, what));
    }
    let mut bytes = Vec::new();
    File::open(path)?
        .take(ADD_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    let more = bytes.len() > ADD_BYTES;
    bytes.truncate(ADD_BYTES);
    // Where the reading stopped may be the middle of a character: at most
    // three bytes of one are left over in either encoding.
    let cuts = if more { 0..4 } else { 0..1 };
    cuts.filter(|cut| *cut <= bytes.len())
        .find_map(|cut| fsutil::decode_text(&bytes[..bytes.len() - cut]))
        .map(|text| (text, more))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "the file is neither UTF-8 nor UTF-16 text",
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        (dir, root)
    }

    #[test]
    fn a_small_file_is_read_whole_and_named_from_the_workspace_root() {
        let (_dir, root) = workspace();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.txt"), "\u{feff}alpha\nbeta\n").unwrap();

        let read = read(&root, "src/a.txt").unwrap();

        assert_eq!(
            read,
            Attachment {
                shown: format!("src{}a.txt", std::path::MAIN_SEPARATOR),
                text: "alpha\nbeta\n".to_owned(),
                cut: false,
            }
        );
    }

    #[test]
    fn no_more_of_a_long_file_is_read_than_is_kept() {
        let (_dir, root) = workspace();
        // Three bytes a character: reading stops inside one.
        std::fs::write(root.join("long.txt"), "\u{3042}".repeat(700_000)).unwrap();
        std::fs::write(root.join("ascii.txt"), "a".repeat(ADD_BYTES + 10)).unwrap();
        let exactly: String = "b".repeat(ADD_LIMIT);
        std::fs::write(root.join("exactly.txt"), &exactly).unwrap();

        let long = read(&root, "long.txt").unwrap();
        assert_eq!(long.text.chars().count(), ADD_LIMIT);
        assert!(long.text.chars().all(|character| character == '\u{3042}'));
        assert!(long.cut);

        let ascii = read(&root, "ascii.txt").unwrap();
        assert_eq!(ascii.text.len(), ADD_LIMIT);
        assert!(ascii.cut);

        let whole = read(&root, "exactly.txt").unwrap();
        assert_eq!(whole.text, exactly);
        assert!(!whole.cut);
    }

    #[test]
    fn utf_16_is_read_and_cut_between_characters() {
        let (_dir, root) = workspace();
        let mut bytes = vec![0xFF, 0xFE];
        // A character outside the basic plane is two units of two bytes.
        for unit in "\u{1f600}".repeat(600_000).encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        std::fs::write(root.join("wide.txt"), bytes).unwrap();

        let read = read(&root, "wide.txt").unwrap();

        assert!(read.cut);
        assert!(read.text.chars().all(|character| character == '\u{1f600}'));
        assert!(read.text.chars().count() <= ADD_LIMIT);
        assert!(read.text.chars().count() > ADD_LIMIT - 4);
    }

    #[test]
    fn what_is_not_a_file_of_text_in_the_workspace_is_refused() {
        let (_dir, root) = workspace();
        let project = root.join("project");
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::write(project.join("blob.bin"), [0x00, 0xFF, 0xC3, 0x28]).unwrap();
        std::fs::write(root.join("secret.txt"), "hidden").unwrap();

        assert_eq!(
            read(&project, "src").unwrap_err(),
            "cannot read src: it is a directory"
        );
        assert_eq!(
            read(&project, "blob.bin").unwrap_err(),
            "cannot read blob.bin: the file is neither UTF-8 nor UTF-16 text"
        );
        assert!(
            read(&project, "missing.txt")
                .unwrap_err()
                .starts_with("cannot read missing.txt: ")
        );
        assert!(read(&project, "../secret.txt").is_err());
    }
}
