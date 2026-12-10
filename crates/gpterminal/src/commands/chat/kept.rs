//! The last unnamed chat, kept in `chat_history.json` as 3.x's chat UI kept
//! it, so that `gpterminal chat` goes on with it: what was
//! shown, a message an entry, in the 3.x layout.
//!
//! ```json
//! {
//!   "messages": [
//!     { "role": "user", "content": "how much disk is free?", "timestamp": "14:02" }
//!   ]
//! }
//! ```

use std::io;
use std::path::{Path, PathBuf};

use gpterminal_agent::engine::Engine;
use gpterminal_core::Failure;
use gpterminal_core::fsutil::{self, Access};
use gpterminal_core::session::TranscriptMessage;
use gpterminal_tui::conversation::KeepUnnamed;
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
struct KeptFile {
    /// 3.x wrote `null` for a chat that had said nothing.
    #[serde(default)]
    messages: Option<Vec<TranscriptMessage>>,
}

/// What the file holds.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Kept {
    /// No file, or a chat that said nothing.
    Nothing,
    Conversation(Vec<TranscriptMessage>),
    /// A file that is not such a chat, and why. The next chat replaces it.
    Unreadable(String),
}

pub(super) fn read(path: &Path) -> Kept {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Kept::Nothing,
        Err(error) => return Kept::Unreadable(error.to_string()),
    };
    match serde_json::from_slice::<KeptFile>(&bytes) {
        Ok(KeptFile {
            messages: Some(messages),
        }) if !messages.is_empty() => Kept::Conversation(messages),
        Ok(_) => Kept::Nothing,
        Err(error) => Kept::Unreadable(error.to_string()),
    }
}

/// Replaces the file with what `transcript` shows. It holds a
/// conversation, so it is the user's alone.
pub(super) fn write(path: &Path, transcript: &[TranscriptMessage]) -> io::Result<()> {
    let file = KeptFile {
        messages: Some(transcript.to_vec()),
    };
    let json = serde_json::to_vec_pretty(&file).map_err(io::Error::other)?;
    fsutil::write_atomic(path, &json, Access::Private)
}

/// What both front ends call to keep a chat that has no session name.
pub(super) fn keeper(path: PathBuf) -> KeepUnnamed {
    Box::new(move |engine: &Engine| {
        write(&path, engine.transcript()).map_err(|error| {
            Failure::new(format!("cannot write {}", path.display())).with_source(error)
        })
    })
}

#[cfg(test)]
mod tests {
    use gpterminal_core::system::{Clock, Timestamp};

    use super::*;

    #[test]
    fn the_file_is_written_in_the_3x_layout_and_read_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("chat_history.json");
        let clock = Clock::fixed(Timestamp::parse("2026-12-09T14:02:00Z").expect("timestamp"));
        let shown = vec![
            TranscriptMessage::new("user", "how much disk is free?", &clock),
            TranscriptMessage::new("assistant", "Run `df -h`.", &clock),
        ];
        write(&path, &shown).expect("write");

        let text = std::fs::read_to_string(&path).expect("read");
        assert!(
            text.starts_with("{\n  \"messages\": [\n    {\n      \"role\": \"user\""),
            "{text}"
        );
        assert!(text.contains("\"timestamp\": \""), "{text}");
        assert_eq!(read(&path), Kept::Conversation(shown));
    }

    #[test]
    fn a_file_3x_wrote_is_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("chat_history.json");
        std::fs::write(
            &path,
            r#"{"messages":[{"role":"user","content":"hi","timestamp":"14:02"},
                            {"role":"assistant","content":"Hello.","timestamp":"14:02"}]}"#,
        )
        .expect("write");
        let Kept::Conversation(messages) = read(&path) else {
            panic!("the chat is read");
        };
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1].content, "Hello.");
        assert_eq!(messages[1].created_at, None);
    }

    #[test]
    fn no_file_and_an_empty_chat_are_nothing_and_a_broken_file_says_why() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("chat_history.json");
        assert_eq!(read(&path), Kept::Nothing);
        std::fs::write(&path, r#"{"messages":null}"#).expect("write");
        assert_eq!(read(&path), Kept::Nothing);
        std::fs::write(&path, r#"{"messages":[]}"#).expect("write");
        assert_eq!(read(&path), Kept::Nothing);
        std::fs::write(&path, "not json").expect("write");
        assert!(matches!(read(&path), Kept::Unreadable(_)));
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_private() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("chat_history.json");
        write(&path, &[]).expect("write");
        let mode = std::fs::metadata(&path).expect("stat").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
