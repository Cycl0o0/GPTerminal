//! File writes that cannot leave a half-written file behind, and text
//! truncation that cannot split a character.

use std::borrow::Cow;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Which permissions a file written by this process gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// The owner only (mode 0600): anything holding secrets or conversations.
    Private,
    /// Readable by everyone (mode 0644).
    Shared,
    /// Whatever the file has now, and 0644 when it is new: for files of the
    /// user's own project, where a script must stay executable and a private
    /// file private.
    Keep,
}

/// Replaces `path` with `contents` in one step: the bytes go to a temporary
/// file in the same directory, are flushed to disk, and the file is renamed
/// over the target. A reader sees the old file or the new one, never a mix,
/// and a crash leaves the old file intact.
///
/// The parent directory is created when missing (owner-only for a private
/// file). When `path` is a symbolic link the file it points to is written,
/// so a configuration kept in a dotfiles checkout stays linked; that holds
/// for a link whose target does not exist yet, too.
///
/// A file its owner has made read-only is not replaced, whatever `access`
/// says: the rename would go through where a plain write is refused, and
/// the write protection would have protected nothing.
pub fn write_atomic(path: &Path, contents: &[u8], access: Access) -> io::Result<()> {
    replace(&resolve_link(path)?, contents, access)
}

/// [`write_atomic`] for a path that was checked before the write and must
/// not lead anywhere else by the time of it: a symbolic link at `path` is
/// not followed. The link itself gives way to the file, and what it pointed
/// to is left as it is.
pub fn replace_atomic(path: &Path, contents: &[u8], access: Access) -> io::Result<()> {
    replace(path, contents, access)
}

/// Puts a file with `contents` where `target` is, whatever is there now.
fn replace(target: &Path, contents: &[u8], access: Access) -> io::Result<()> {
    // Not followed: the rename below replaces what has the name, and a link
    // has no permissions of its own to keep or to honour.
    let existing = match fs::symlink_metadata(target) {
        Ok(meta) if meta.file_type().is_symlink() => None,
        Ok(meta) => Some(meta.permissions()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    if existing.as_ref().is_some_and(owner_cannot_write) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the file is read-only",
        ));
    }
    let dir = match target.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    match access {
        Access::Private => create_private_dir(&dir)?,
        Access::Shared | Access::Keep => fs::create_dir_all(&dir)?,
    }

    // The temporary file is created with mode 0600, so a private file is
    // never readable by others, not even before the rename.
    let mut temp = tempfile::Builder::new().prefix(".tmp-").tempfile_in(&dir)?;
    temp.write_all(contents)?;
    temp.as_file().sync_all()?;
    set_mode(temp.as_file(), access, existing.as_ref())?;
    temp.persist(target).map_err(|error| error.error)?;
    sync_dir(&dir);
    Ok(())
}

/// Follows `path` through symbolic links to the file a write must replace.
/// Unlike `canonicalize` this also works when the last link points at a file
/// that does not exist yet.
fn resolve_link(path: &Path) -> io::Result<PathBuf> {
    let mut target = path.to_path_buf();
    // Forty is where Linux itself gives up on a chain of links.
    for _ in 0..40 {
        match fs::symlink_metadata(&target) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let link = fs::read_link(&target)?;
                target = match target.parent() {
                    Some(parent) => parent.join(link),
                    None => link,
                };
            }
            _ => return Ok(target),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "too many levels of symbolic links",
    ))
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

#[cfg(unix)]
fn set_mode(file: &File, access: Access, existing: Option<&fs::Permissions>) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = match (access, existing) {
        (Access::Private, _) => 0o600,
        (Access::Shared, _) | (Access::Keep, None) => 0o644,
        (Access::Keep, Some(existing)) => existing.mode() & 0o777,
    };
    file.set_permissions(fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_mode(_file: &File, _access: Access, _existing: Option<&fs::Permissions>) -> io::Result<()> {
    Ok(())
}

/// Makes the rename itself durable. Best effort: not every file system lets a
/// directory be synced, and the data is already safe either way.
#[cfg(unix)]
fn sync_dir(dir: &Path) {
    if let Ok(handle) = File::open(dir) {
        let _ = handle.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_dir(_dir: &Path) {}

/// Creates a directory and its missing parents, readable by the owner only
/// (mode 0700). A directory that already exists keeps its permissions.
pub fn create_private_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

/// An exclusive advisory lock that serialises read-modify-write cycles on a
/// state file across processes. The lock is held on a sibling file
/// (`<name>.lock`), because the state file itself is replaced by a rename on
/// every write. It is released when the guard is dropped or the process dies.
#[derive(Debug)]
pub struct FileLock {
    file: File,
}

impl FileLock {
    /// Blocks until the lock for `target` is free.
    pub fn acquire(target: &Path) -> io::Result<FileLock> {
        let mut name = target
            .file_name()
            .map(|name| name.to_os_string())
            .unwrap_or_default();
        name.push(".lock");
        let lock_path = target.with_file_name(name);
        if let Some(parent) = lock_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            create_private_dir(parent)?;
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        file.lock()?;
        Ok(FileLock { file })
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Reads a text file in the encodings 3.x's YAML parser accepted: UTF-8 with
/// or without a byte-order mark, and UTF-16 with one. Editors and shells on
/// Windows write both (Notepad, `>` and `Out-File` of PowerShell 5.1).
pub fn read_text(path: &Path) -> io::Result<String> {
    decode_text(&fs::read(path)?).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "the file is neither UTF-8 nor UTF-16 text",
        )
    })
}

/// The text of `bytes` without its byte-order mark. `None` when the bytes
/// are not text in the encoding their first bytes announce.
pub fn decode_text(bytes: &[u8]) -> Option<String> {
    let utf16 = |units: &[u8], read: fn([u8; 2]) -> u16| {
        let (pairs, rest) = units.as_chunks::<2>();
        if !rest.is_empty() {
            return None;
        }
        let units: Vec<u16> = pairs.iter().map(|pair| read(*pair)).collect();
        String::from_utf16(&units).ok()
    };
    match bytes {
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8(rest.to_vec()).ok(),
        [0xFF, 0xFE, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, u16::from_be_bytes),
        _ => String::from_utf8(bytes.to_vec()).ok(),
    }
}

/// The first `max_chars` characters of `text`.
pub fn head(text: &str, max_chars: usize) -> &str {
    match text.char_indices().nth(max_chars) {
        Some((index, _)) => &text[..index],
        None => text,
    }
}

/// The last `max_chars` characters of `text`.
pub fn tail(text: &str, max_chars: usize) -> &str {
    if max_chars == 0 {
        return "";
    }
    match text.char_indices().rev().nth(max_chars - 1) {
        Some((index, _)) => &text[index..],
        None => text,
    }
}

/// `text` cut down to `max_chars` characters by dropping its middle: the
/// first half and the last half of the budget survive, joined by whatever
/// `marker` returns for the number of characters dropped. Text within the
/// budget is returned as it is.
pub fn head_and_tail(
    text: &str,
    max_chars: usize,
    marker: impl FnOnce(usize) -> String,
) -> Cow<'_, str> {
    let total = text.chars().count();
    if total <= max_chars {
        return Cow::Borrowed(text);
    }
    let head_chars = max_chars / 2;
    let tail_chars = max_chars - head_chars;
    let mut out = String::with_capacity(text.len().min(max_chars * 4 + 64));
    out.push_str(head(text, head_chars));
    out.push_str(&marker(total - max_chars));
    out.push_str(tail(text, tail_chars));
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_creates_the_directory_and_replaces_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state").join("file.json");
        write_atomic(&path, b"one", Access::Private).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"one");
        write_atomic(&path, b"two, longer", Access::Private).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two, longer");

        let leftovers: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(leftovers, ["file.json"], "no temporary file may remain");
    }

    #[cfg(unix)]
    #[test]
    fn private_files_and_directories_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state").join("secret");
        write_atomic(&path, b"x", Access::Private).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);

        let shared = dir.path().join("shared");
        write_atomic(&shared, b"x", Access::Shared).unwrap();
        assert_eq!(mode(&shared), 0o644);
    }

    #[cfg(unix)]
    #[test]
    fn rewriting_a_loose_file_as_private_tightens_it() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        fs::write(&path, b"old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        write_atomic(&path, b"new", Access::Private).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_file_stays_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("dotfiles").join("config.yaml");
        fs::create_dir_all(real.parent().unwrap()).unwrap();
        fs::write(&real, b"old").unwrap();
        let link = dir.path().join("config.yaml");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        write_atomic(&link, b"new", Access::Private).unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(&real).unwrap(), b"new");
    }

    #[cfg(unix)]
    #[test]
    fn keep_preserves_the_mode_of_an_existing_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        for existing in [0o755, 0o600, 0o640, 0o700] {
            let path = dir.path().join(format!("file-{existing:o}"));
            fs::write(&path, b"old").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(existing)).unwrap();
            write_atomic(&path, b"new", Access::Keep).unwrap();
            assert_eq!(fs::read(&path).unwrap(), b"new");
            assert_eq!(mode(&path), existing, "{existing:o}");
        }

        let fresh = dir.path().join("fresh");
        write_atomic(&fresh, b"new", Access::Keep).unwrap();
        assert_eq!(mode(&fresh), 0o644);
    }

    #[cfg(unix)]
    #[test]
    fn a_read_only_file_is_refused_and_left_as_it_was() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("locked");
        fs::write(&path, b"old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
        for access in [Access::Keep, Access::Shared, Access::Private] {
            let error = write_atomic(&path, b"new", access).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{access:?}");
            assert_eq!(error.to_string(), "the file is read-only");
        }
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o444
        );
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, ["locked"], "no temporary file may remain");
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_a_file_that_does_not_exist_yet_is_written_through() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("config.yaml");
        std::os::unix::fs::symlink("dotfiles/config.yaml", &link).unwrap();

        write_atomic(&link, b"new", Access::Private).unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link must stay a link"
        );
        let real = dir.path().join("dotfiles").join("config.yaml");
        assert_eq!(fs::read(&real).unwrap(), b"new");
    }

    #[cfg(unix)]
    #[test]
    fn a_chain_of_links_is_followed_and_a_loop_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        fs::write(&real, b"old").unwrap();
        std::os::unix::fs::symlink("real", dir.path().join("second")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("second"), dir.path().join("first")).unwrap();
        write_atomic(&dir.path().join("first"), b"new", Access::Shared).unwrap();
        assert_eq!(fs::read(&real).unwrap(), b"new");

        std::os::unix::fs::symlink("b", dir.path().join("a")).unwrap();
        std::os::unix::fs::symlink("a", dir.path().join("b")).unwrap();
        let error = write_atomic(&dir.path().join("a"), b"x", Access::Shared).unwrap_err();
        assert_eq!(error.to_string(), "too many levels of symbolic links");
    }

    #[cfg(unix)]
    #[test]
    fn replacing_puts_the_file_where_a_link_was_and_leaves_its_target_alone() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        fs::write(&outside, b"theirs").unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o600)).unwrap();
        fs::create_dir(dir.path().join("elsewhere")).unwrap();

        for (name, target) in [
            ("to-a-file", outside.clone()),
            ("to-nothing", dir.path().join("missing")),
            ("to-a-directory", dir.path().join("elsewhere")),
        ] {
            let path = dir.path().join(name);
            symlink(&target, &path).unwrap();
            replace_atomic(&path, b"ours", Access::Keep).unwrap();
            let meta = fs::symlink_metadata(&path).unwrap();
            assert!(meta.is_file(), "{name}: the link must be gone");
            // A new file, not one that took over what the link pointed to.
            assert_eq!(meta.permissions().mode() & 0o777, 0o644, "{name}");
            assert_eq!(fs::read(&path).unwrap(), b"ours", "{name}");
        }
        assert_eq!(fs::read(&outside).unwrap(), b"theirs");
        assert!(!dir.path().join("missing").exists());
        assert_eq!(
            fs::read_dir(dir.path().join("elsewhere")).unwrap().count(),
            0
        );
    }

    #[cfg(unix)]
    #[test]
    fn replacing_a_plain_file_behaves_as_writing_it_does() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;

        let script = dir.path().join("run.sh");
        fs::write(&script, b"old").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        replace_atomic(&script, b"new", Access::Keep).unwrap();
        assert_eq!(fs::read(&script).unwrap(), b"new");
        assert_eq!(mode(&script), 0o755);

        let fresh = dir.path().join("made").join("fresh");
        replace_atomic(&fresh, b"new", Access::Keep).unwrap();
        assert_eq!(fs::read(&fresh).unwrap(), b"new");

        let locked = dir.path().join("locked");
        fs::write(&locked, b"old").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o444)).unwrap();
        let error = replace_atomic(&locked, b"new", Access::Keep).unwrap_err();
        assert_eq!(error.to_string(), "the file is read-only");
        assert_eq!(fs::read(&locked).unwrap(), b"old");
    }

    #[test]
    fn text_is_read_with_or_without_a_byte_order_mark() {
        let text = "provider: anthropic\nnote: caf\u{e9} \u{1F600}\n";
        let utf16 = |write: fn(u16) -> [u8; 2], mark: [u8; 2]| {
            let mut bytes = mark.to_vec();
            bytes.extend(text.encode_utf16().flat_map(write));
            bytes
        };
        let with_utf8_mark = [&[0xEF, 0xBB, 0xBF][..], text.as_bytes()].concat();
        for bytes in [
            text.as_bytes().to_vec(),
            with_utf8_mark,
            utf16(u16::to_le_bytes, [0xFF, 0xFE]),
            utf16(u16::to_be_bytes, [0xFE, 0xFF]),
        ] {
            assert_eq!(decode_text(&bytes).as_deref(), Some(text));
        }
        assert_eq!(decode_text(b"").as_deref(), Some(""));
        assert_eq!(decode_text(&[0xEF, 0xBB, 0xBF]).as_deref(), Some(""));
    }

    #[test]
    fn bytes_that_are_not_text_are_refused() {
        // Not UTF-8, half a UTF-16 unit, an unpaired surrogate.
        assert_eq!(decode_text(&[0x66, 0xFF, 0x66]), None);
        assert_eq!(decode_text(&[0xFF, 0xFE, 0x41]), None);
        assert_eq!(decode_text(&[0xFF, 0xFE, 0x00, 0xD8]), None);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("binary");
        fs::write(&path, [0x66, 0xFF, 0x66]).unwrap();
        let error = read_text(&path).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            error.to_string(),
            "the file is neither UTF-8 nor UTF-16 text"
        );
    }

    #[test]
    fn a_failed_write_leaves_the_old_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        write_atomic(&path, b"old", Access::Private).unwrap();
        // A directory in the way of the parent makes the write fail early.
        let blocked = path.join("child");
        assert!(write_atomic(&blocked, b"new", Access::Private).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"old");
    }

    #[test]
    fn create_private_dir_accepts_an_existing_directory() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("a").join("b");
        create_private_dir(&nested).unwrap();
        create_private_dir(&nested).unwrap();
        assert!(nested.is_dir());
    }

    #[test]
    fn the_lock_excludes_a_second_holder_until_it_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("usage.json");
        let lock = FileLock::acquire(&target).unwrap();
        let lock_path = dir.path().join("usage.json.lock");
        assert!(lock_path.exists());
        assert!(!target.exists(), "locking must not create the state file");

        let second = File::open(&lock_path).unwrap();
        assert!(matches!(
            second.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
        drop(lock);
        second.try_lock().expect("free after the guard is dropped");
    }

    #[test]
    fn head_and_tail_count_characters_not_bytes() {
        let text = "aé😀z";
        assert_eq!(head(text, 0), "");
        assert_eq!(head(text, 2), "aé");
        assert_eq!(head(text, 3), "aé😀");
        assert_eq!(head(text, 10), text);
        assert_eq!(tail(text, 0), "");
        assert_eq!(tail(text, 2), "😀z");
        assert_eq!(tail(text, 3), "é😀z");
        assert_eq!(tail(text, 10), text);
    }

    #[test]
    fn head_and_tail_drops_the_middle_and_reports_how_much() {
        let marker = |omitted: usize| format!("[{omitted}]");
        assert_eq!(head_and_tail("abcdef", 6, marker), "abcdef");
        assert!(matches!(
            head_and_tail("abcdef", 6, marker),
            Cow::Borrowed(_)
        ));
        assert_eq!(head_and_tail("abcdefghij", 4, marker), "ab[6]ij");
        assert_eq!(head_and_tail("abcdefghij", 5, marker), "ab[5]hij");
        assert_eq!(head_and_tail("ééééééé", 2, marker), "é[5]é");
        assert_eq!(head_and_tail("abc", 0, marker), "[3]");
    }
}
