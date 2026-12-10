//! The text a command is given to work on: a file of the user's, or what
//! was piped in. Nothing here writes anything.
//!
//! All of it is data for a model to read. It travels inside a fence its
//! content cannot close, and no command acts on what it says.

use std::borrow::Cow;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;
use std::time::Duration;

use gpterminal_core::Failure;
use gpterminal_core::fsutil;
use gpterminal_ui::components::{Spinner, Status};
use tokio_util::sync::CancellationToken;

use crate::context::Ctx;

/// How much piped input is read, as in 3.x.
const MAX_PIPED_BYTES: usize = 2_000_000;

/// The largest file that is opened. A model is shown the first hundred
/// thousand characters or so of a text; a file beyond this size is a log or
/// a dump whose start is rarely the part that matters.
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// How long piped input may take to end before the wait is mentioned.
const SAY_WAITING_AFTER: Duration = Duration::from_secs(2);

/// Ends piped input that was longer than [`MAX_PIPED_BYTES`].
const PIPED_CUT: &str = "\n...[stdin truncated]";

/// Text read for a model, and whether it is exactly what was there.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::commands) struct Decoded {
    pub text: String,
    /// Bytes that are no text in the input's encoding were replaced by
    /// U+FFFD.
    pub replaced: bool,
}

/// The text of `bytes`: UTF-8, or UTF-16 behind a byte-order mark. `None`
/// for binary content.
///
/// Stray bytes in otherwise readable text (a log with a Latin-1 name in it)
/// are replaced instead of refused. That is only right for text a model
/// reads and nobody writes back, and the caller says so to the user.
pub(in crate::commands) fn decode(bytes: &[u8]) -> Option<Decoded> {
    if let Some(text) = fsutil::decode_text(bytes) {
        return (!text.contains('\0')).then_some(Decoded {
            text,
            replaced: false,
        });
    }
    if bytes.contains(&0) {
        return None;
    }
    Some(Decoded {
        text: String::from_utf8_lossy(bytes).into_owned(),
        replaced: true,
    })
}

/// The bytes of `file`, which a command reads to show a model. `file` is
/// the path as the user wrote it, relative to `dir` unless it has a root;
/// messages name it that way.
///
/// Only a regular file is read. A named pipe would hold the command until
/// something writes to it, and a device such as `/dev/zero` never ends;
/// neither has a size to check beforehand. The read stops one byte past
/// the limit whatever the size said, and runs off the async threads, so
/// that Ctrl-C ends a read that hangs (on a network file system).
pub(in crate::commands) async fn file_bytes(
    dir: &Path,
    file: &Path,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, Failure> {
    let shown = file.display().to_string();
    let path = dir.join(file);
    let reading = tokio::task::spawn_blocking(move || read_regular(&path));
    let read = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(Failure::interrupted()),
        read = reading => read,
    };
    match read {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(refused)) => Err(refused.failure(&shown)),
        Err(error) => Err(Failure::new(format!("cannot read {shown}")).with_source(error)),
    }
}

/// Why a file was not read.
#[derive(Debug)]
enum Unread {
    Failed(io::Error),
    Directory,
    NotRegular,
    TooLarge(u64),
}

impl Unread {
    fn failure(self, shown: &str) -> Failure {
        match self {
            Unread::Failed(error) => match error.kind() {
                io::ErrorKind::NotFound => Failure::new(format!("{shown} does not exist")),
                io::ErrorKind::PermissionDenied => {
                    Failure::new(format!("{shown} cannot be read: permission denied"))
                }
                _ => Failure::new(format!("cannot read {shown}")).with_source(error),
            },
            Unread::Directory => Failure::new(format!("{shown} is a directory")),
            Unread::NotRegular => Failure::new(format!(
                "{shown} is not a regular file (a pipe or a device)"
            )),
            Unread::TooLarge(size) => Failure::new(format!(
                "{shown} is {}; only files up to {} are read",
                mib(size),
                mib(MAX_FILE_BYTES)
            ))
            .with_hint("pipe in the part that matters, for example the output of `tail -n 1000`"),
        }
    }
}

fn read_regular(path: &Path) -> Result<Vec<u8>, Unread> {
    let kind = |meta: &fs::Metadata| {
        if meta.is_dir() {
            Err(Unread::Directory)
        } else if !meta.is_file() {
            Err(Unread::NotRegular)
        } else if meta.len() > MAX_FILE_BYTES {
            Err(Unread::TooLarge(meta.len()))
        } else {
            Ok(())
        }
    };
    // Looked at before it is opened: opening a named pipe already waits.
    kind(&fs::metadata(path).map_err(Unread::Failed)?)?;
    let file = File::open(path).map_err(Unread::Failed)?;
    // And again once open, for a file that was swapped in between.
    kind(&file.metadata().map_err(Unread::Failed)?)?;
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(Unread::Failed)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(Unread::TooLarge(bytes.len() as u64));
    }
    Ok(bytes)
}

/// `bytes` in mebibytes, rounded up to a tenth, so that a size past a limit
/// never reads as the limit itself.
pub(in crate::commands) fn mib(bytes: u64) -> String {
    const MIB: u64 = 1024 * 1024;
    let tenths = bytes.saturating_mul(10).div_ceil(MIB);
    match tenths % 10 {
        0 => format!("{} MiB", tenths / 10),
        tenth => format!("{}.{tenth} MiB", tenths / 10),
    }
}

/// What `file` holds, for a command that only reads it.
pub(in crate::commands) async fn text_file(
    dir: &Path,
    file: &Path,
    cancel: &CancellationToken,
) -> Result<Decoded, Failure> {
    let bytes = file_bytes(dir, file, cancel).await?;
    decode(&bytes).ok_or_else(|| binary(&file.display().to_string()))
}

/// What `file` holds, byte for byte, for a command that works on the exact
/// text: one that turns the file into another file.
pub(in crate::commands) async fn exact_text_file(
    dir: &Path,
    file: &Path,
    cancel: &CancellationToken,
) -> Result<String, Failure> {
    let bytes = file_bytes(dir, file, cancel).await?;
    exact_text(&file.display().to_string(), &bytes)
}

/// `bytes`, the content of the file shown to the user as `shown`, when they
/// are UTF-8 text. Nothing is decoded approximately: what a model returns
/// for such a file is written to disk.
pub(in crate::commands) fn exact_text(shown: &str, bytes: &[u8]) -> Result<String, Failure> {
    if bytes.contains(&0) {
        return Err(binary(shown));
    }
    String::from_utf8(bytes.to_vec()).map_err(|_| {
        Failure::new(format!("{shown} is not UTF-8 text"))
            .with_hint("convert the file to UTF-8 first, for example with `iconv`")
    })
}

/// The wording 3.x refused a binary file with; scripts match on it.
fn binary(shown: &str) -> Failure {
    Failure::new(format!("{shown} appears to be a binary file"))
}

/// What was piped into the command, trimmed. `None` when stdin is a
/// terminal or held nothing: the caller then works on what its arguments
/// name.
///
/// Call it only when no argument names the input. Reading waits until the
/// other end closes the pipe, and a parent that keeps it open (an editor
/// task, an agent) would hold up a command that never needed it.
pub(in crate::commands) async fn piped(ctx: &Ctx) -> anyhow::Result<Option<String>> {
    if ctx.term.stdin_is_terminal() {
        return Ok(None);
    }
    let waiting = Spinner::start(&ctx.term, "reading piped input");
    let stop = ctx.interrupts.token();
    let mut reading = tokio::task::spawn_blocking(|| read_limited(io::stdin().lock()));
    // Where no spinner can be shown, a line says what the command waits
    // for: a parent that never closes the pipe then finds out why nothing
    // happens, which under 3.x it could not.
    let mut silent = !ctx.term.err().caps().tty;
    let read = loop {
        // A read from a pipe nobody writes to cannot be stopped: the
        // command stops waiting for it, and the process ends with the
        // thread blocked.
        tokio::select! {
            read = &mut reading => break read?,
            () = stop.cancelled() => return Err(Failure::interrupted().into()),
            () = tokio::time::sleep(SAY_WAITING_AFTER), if silent => {
                silent = false;
                ctx.term.err().show(&Status::info(
                    "waiting for standard input to end; close it, or name what to read on the \
                     command line",
                ))?;
            }
        }
    };
    drop(waiting);
    let bytes =
        read.map_err(|error| Failure::new("cannot read standard input").with_source(error))?;
    let Some(piped) = piped_text(&bytes)? else {
        return Ok(None);
    };
    if piped.cut {
        ctx.term.err().show(&Status::caution(format!(
            "the piped input is longer than {} MB; the rest was not read",
            MAX_PIPED_BYTES / 1_000_000
        )))?;
    }
    if piped.replaced {
        report_replaced(ctx, "the piped input")?;
    }
    Ok(Some(piped.text))
}

/// Up to one byte past the limit, which tells input of exactly the limit
/// from input that goes on.
fn read_limited(input: impl Read) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    input
        .take(MAX_PIPED_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[derive(Debug, PartialEq, Eq)]
struct Piped {
    text: String,
    cut: bool,
    replaced: bool,
}

/// The text of what [`read_limited`] returned; `None` when it is blank.
fn piped_text(bytes: &[u8]) -> Result<Option<Piped>, Failure> {
    let cut = bytes.len() > MAX_PIPED_BYTES;
    let mut kept = &bytes[..bytes.len().min(MAX_PIPED_BYTES)];
    if cut
        && let Err(error) = std::str::from_utf8(kept)
        && error.error_len().is_none()
    {
        // The limit fell inside a character: that is no stray byte.
        kept = &kept[..error.valid_up_to()];
    }
    let decoded = decode(kept).ok_or_else(|| {
        Failure::new("the piped input appears to be binary")
            .with_hint("pipe text in, or name the file on the command line")
    })?;
    let mut text = decoded.text.trim().to_owned();
    if text.is_empty() {
        return Ok(None);
    }
    if cut {
        text.push_str(PIPED_CUT);
    }
    Ok(Some(Piped {
        text,
        cut,
        replaced: decoded.replaced,
    }))
}

/// `text` when it has at most `limit` characters; otherwise its first
/// `limit` characters, cut on a character boundary, with `marker` after
/// them. The second value is the length of the whole text when it was cut.
pub(in crate::commands) fn limited<'t>(
    text: &'t str,
    limit: usize,
    marker: &str,
) -> (Cow<'t, str>, Option<usize>) {
    // A text of at most `limit` bytes has at most `limit` characters.
    if text.len() <= limit {
        return (Cow::Borrowed(text), None);
    }
    let total = text.chars().count();
    if total <= limit {
        return (Cow::Borrowed(text), None);
    }
    let mut kept = fsutil::head(text, limit).to_owned();
    kept.push_str(marker);
    (Cow::Owned(kept), Some(total))
}

/// Tells the user that the model sees only the start of `what`. 3.x cut in
/// silence, and an answer about the first part of a file read as an answer
/// about all of it.
pub(in crate::commands) fn report_cut(
    ctx: &Ctx,
    what: &str,
    total: usize,
    limit: usize,
) -> io::Result<()> {
    ctx.term.err().show(&Status::caution(format!(
        "{what} is {total} characters long; only the first {limit} are sent"
    )))
}

/// Tells the user that `what` held bytes that are no text and were replaced.
pub(in crate::commands) fn report_replaced(ctx: &Ctx, what: &str) -> io::Result<()> {
    ctx.term.err().show(&Status::caution(format!(
        "{what} is not all UTF-8; bytes that are not were replaced"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_decoded_and_binary_content_is_not() {
        assert_eq!(
            decode("héllo\n".as_bytes()),
            Some(Decoded {
                text: "héllo\n".into(),
                replaced: false
            })
        );
        // UTF-16 behind its mark, as PowerShell 5.1 writes a redirect.
        let utf16: Vec<u8> = [0xFF, 0xFE]
            .into_iter()
            .chain("hi".encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        assert_eq!(
            decode(&utf16).map(|decoded| decoded.text),
            Some("hi".into())
        );
        assert_eq!(decode(b"\x7fELF\0\0\x01"), None);

        let latin1 = decode(b"caf\xe9 au lait").expect("still readable");
        assert_eq!(latin1.text, "caf\u{fffd} au lait");
        assert!(latin1.replaced);
    }

    #[tokio::test]
    async fn a_file_that_is_worked_on_exactly_must_be_utf8() {
        let none = CancellationToken::new();
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        fs::write(dir.join("latin1.txt"), b"caf\xe9\n").unwrap();
        fs::write(dir.join("a.out"), b"\x7fELF\0\0").unwrap();
        fs::create_dir(dir.join("src")).unwrap();
        let (latin1, binary) = (Path::new("latin1.txt"), Path::new("a.out"));

        let refused = exact_text_file(dir, latin1, &none).await.unwrap_err();
        assert_eq!(refused.message(), "latin1.txt is not UTF-8 text");
        assert!(refused.hint().is_some());
        assert_eq!(
            exact_text_file(dir, binary, &none)
                .await
                .unwrap_err()
                .message(),
            "a.out appears to be a binary file"
        );
        assert_eq!(
            text_file(dir, binary, &none).await.unwrap_err().message(),
            "a.out appears to be a binary file"
        );
        assert_eq!(
            text_file(dir, Path::new("missing.txt"), &none)
                .await
                .unwrap_err()
                .message(),
            "missing.txt does not exist"
        );
        assert_eq!(
            text_file(dir, Path::new("src"), &none)
                .await
                .unwrap_err()
                .message(),
            "src is a directory"
        );
        assert!(text_file(dir, latin1, &none).await.unwrap().replaced);
        // A path with a root is read where it says.
        let rooted = dir.join("latin1.txt");
        assert!(
            text_file(Path::new("elsewhere"), &rooted, &none)
                .await
                .is_ok()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn only_a_regular_file_is_read() {
        let none = CancellationToken::new();
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("ff");
        let made = gpterminal_exec::Program::new("mkfifo")
            .arg(&fifo)
            .output_blocking()
            .unwrap();
        assert!(made.success());
        // Nothing ever writes to it: a read would wait forever.
        let refused = file_bytes(dir.path(), Path::new("ff"), &none)
            .await
            .unwrap_err();
        assert_eq!(
            refused.message(),
            "ff is not a regular file (a pipe or a device)"
        );
        let refused = file_bytes(Path::new("/"), Path::new("/dev/zero"), &none)
            .await
            .unwrap_err();
        assert_eq!(
            refused.message(),
            "/dev/zero is not a regular file (a pipe or a device)"
        );
    }

    #[tokio::test]
    async fn a_file_past_the_limit_is_refused_in_mib() {
        let none = CancellationToken::new();
        let dir = tempfile::tempdir().unwrap();
        let huge = File::create(dir.path().join("huge.log")).unwrap();
        huge.set_len(MAX_FILE_BYTES + 1024 * 1024).unwrap();
        let refused = file_bytes(dir.path(), Path::new("huge.log"), &none)
            .await
            .unwrap_err();
        assert_eq!(
            refused.message(),
            "huge.log is 65 MiB; only files up to 64 MiB are read"
        );
        assert!(refused.hint().is_some());
    }

    #[tokio::test]
    async fn an_interrupted_read_ends_as_an_interruption() {
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), "a\n").unwrap();
        let interrupted = file_bytes(dir.path(), Path::new("a.txt"), &cancelled)
            .await
            .unwrap_err();
        assert_eq!(interrupted.exit_code(), 130);
    }

    #[test]
    fn a_size_is_rounded_up_to_a_tenth_of_a_mib() {
        assert_eq!(mib(10 * 1024 * 1024), "10 MiB");
        assert_eq!(mib(10 * 1024 * 1024 + 1), "10.1 MiB");
        assert_eq!(mib(11_534_336), "11 MiB");
        assert_eq!(mib(68_157_440), "65 MiB");
    }

    #[test]
    fn piped_input_is_trimmed_and_blank_input_is_none() {
        assert_eq!(piped_text(b"  \n\t\n").unwrap(), None);
        assert_eq!(piped_text(b"").unwrap(), None);
        assert_eq!(
            piped_text(b"\n diff --git a/x b/x\n\n").unwrap(),
            Some(Piped {
                text: "diff --git a/x b/x".into(),
                cut: false,
                replaced: false
            })
        );
        let binary = piped_text(b"\0\x01\x02").unwrap_err();
        assert_eq!(binary.message(), "the piped input appears to be binary");
        // Shared by review, explain-diff and read: no other command's usage.
        assert_eq!(
            binary.hint(),
            Some("pipe text in, or name the file on the command line")
        );
    }

    #[test]
    fn piped_input_past_the_limit_is_cut_and_marked() {
        let long = read_limited(io::repeat(b'a').take(MAX_PIPED_BYTES as u64 + 500)).unwrap();
        assert_eq!(long.len(), MAX_PIPED_BYTES + 1);
        let piped = piped_text(&long).unwrap().unwrap();
        assert!(piped.cut);
        assert_eq!(piped.text.len(), MAX_PIPED_BYTES + PIPED_CUT.len());
        assert!(piped.text.ends_with("a\n...[stdin truncated]"));

        let exact = read_limited(io::repeat(b'a').take(MAX_PIPED_BYTES as u64)).unwrap();
        assert!(!piped_text(&exact).unwrap().unwrap().cut);

        // The limit falls inside the last character; it is dropped, not
        // reported as a byte that is no text.
        let mut split = vec![b'a'; MAX_PIPED_BYTES - 1];
        split.extend_from_slice("é!".as_bytes());
        let piped = piped_text(&split).unwrap().unwrap();
        assert!(piped.cut && !piped.replaced);
        assert!(piped.text.ends_with("a\n...[stdin truncated]"));
    }

    #[test]
    fn a_long_text_is_cut_on_a_character_boundary() {
        assert_eq!(limited("short", 10, "...").0, "short");
        let (cut, total) = limited("ééééé", 3, "\n...[truncated]");
        assert_eq!(cut, "ééé\n...[truncated]");
        assert_eq!(total, Some(5));
        // Six bytes, three characters: within a limit of three.
        assert_eq!(limited("ééé", 3, "..."), (Cow::Borrowed("ééé"), None));
    }
}
