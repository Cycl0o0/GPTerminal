//! Where an MCP server's stderr goes: a log file, never the terminal, which a
//! full-screen interface owns.

use std::path::{Path, PathBuf};

use gpterminal_core::Redactor;
use gpterminal_core::fsutil::create_private_dir;
use tokio::fs::{File, OpenOptions};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

/// A log left by earlier sessions is started over once it is larger.
const KEPT_BYTES: u64 = 1024 * 1024;

/// What one session may add. A server that never stops complaining fills
/// this and no more of the disk.
const SESSION_BYTES: usize = 4 * 1024 * 1024;

const FULL: &str = "[gpterminal] the log is full for this session; the rest is dropped\n";

/// The stderr log of one server. Writing never fails: a log that cannot be
/// opened or written is given up on, and the server runs without one.
pub(super) struct ServerLog {
    path: PathBuf,
    opened: bool,
    redactor: Redactor,
    sink: Mutex<Sink>,
}

struct Sink {
    file: Option<File>,
    room: usize,
}

impl ServerLog {
    pub(super) async fn open(dir: &Path, server: &str, redactor: Redactor) -> ServerLog {
        let path = dir.join(file_name(server));
        let file = open(dir, &path).await.ok();
        ServerLog {
            path,
            opened: file.is_some(),
            redactor,
            sink: Mutex::new(Sink {
                file,
                room: SESSION_BYTES,
            }),
        }
    }

    /// The file, when there is one to read.
    pub(super) fn path(&self) -> Option<&Path> {
        self.opened.then_some(self.path.as_path())
    }

    /// Appends one line, with secrets masked: the log outlives the session
    /// and a server prints whatever it likes.
    pub(super) async fn line(&self, text: &str) {
        let mut sink = self.sink.lock().await;
        let Sink { file: open, room } = &mut *sink;
        let Some(file) = open else {
            return;
        };
        let mut line = self.redactor.redact(text).into_owned();
        line.push('\n');
        let last = line.len() > *room;
        if last {
            line = FULL.to_owned();
        }
        let written = async {
            file.write_all(line.as_bytes()).await?;
            file.flush().await
        }
        .await;
        if last || written.is_err() {
            *open = None;
        } else {
            *room -= line.len();
        }
    }
}

/// How much of a server's name its file name shows.
const SHOWN_NAME_CHARS: usize = 64;

/// `mcp-<server>.log`. A server name is whatever the configuration says, so
/// anything that could leave the directory or upset a file system is
/// replaced, and a long name is cut.
///
/// No two servers may end up with one file: each would start it over and
/// fill it without regard for the other. So a name that does not go into
/// the file name as it is gets a mark made from the whole of it. Capital
/// letters count as changed too, because some file systems do not tell
/// them from small ones.
fn file_name(server: &str) -> String {
    let safe: String = server
        .chars()
        .take(SHOWN_NAME_CHARS)
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if safe == server && !server.contains(|c: char| c.is_ascii_uppercase()) {
        format!("mcp-{safe}.log")
    } else {
        format!("mcp-{safe}-{:08x}.log", mark(server))
    }
}

/// FNV-1a: the same for a name in every session, so that a server keeps
/// its file.
fn mark(name: &str) -> u32 {
    name.bytes().fold(0x811c_9dc5, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    })
}

async fn open(dir: &Path, path: &Path) -> std::io::Result<File> {
    create_private_dir(dir)?;
    if let Ok(existing) = tokio::fs::metadata(path).await
        && existing.len() > KEPT_BYTES
    {
        tokio::fs::remove_file(path).await?;
    }
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    // Masking is best effort, and what a server prints is the user's alone.
    #[cfg(unix)]
    options.mode(0o600);
    options.open(path).await
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn read(log: &ServerLog) -> String {
        tokio::fs::read_to_string(&log.path).await.unwrap()
    }

    #[tokio::test]
    async fn lines_are_appended_to_a_file_named_after_the_server() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("logs");
        let log = ServerLog::open(&logs, "github", Redactor::new()).await;
        log.line("first").await;
        log.line("second").await;
        assert_eq!(log.path(), Some(logs.join("mcp-github.log").as_path()));
        assert_eq!(read(&log).await, "first\nsecond\n");

        let again = ServerLog::open(&logs, "github", Redactor::new()).await;
        again.line("third").await;
        assert_eq!(read(&again).await, "first\nsecond\nthird\n");
    }

    #[tokio::test]
    async fn a_server_name_cannot_leave_the_log_directory() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("logs");
        let log = ServerLog::open(&logs, "../../etc/x y", Redactor::new()).await;
        log.line("kept inside").await;
        assert_eq!(
            log.path(),
            Some(logs.join("mcp-.._.._etc_x_y-aae9b143.log").as_path())
        );
        assert_eq!(read(&log).await, "kept inside\n");
    }

    #[test]
    fn no_two_server_names_share_a_file() {
        // Plain names are the file name, as the documentation says.
        assert_eq!(file_name("github"), "mcp-github.log");
        assert_eq!(file_name("my.server_2-b"), "mcp-my.server_2-b.log");

        let long = "x".repeat(80);
        let groups: [&[&str]; 4] = [
            // Alike once the characters no file name should hold are gone.
            &["a b/c", "a_b_c", "a:b:c"],
            &["中文", "日本", "__"],
            // Alike to a file system that ignores case.
            &["GitHub", "github", "GITHUB"],
            // Alike in everything a file name has room for.
            &[&long, &long[..64], &long[..79]],
        ];
        for names in groups {
            let mut files: Vec<String> = names
                .iter()
                .map(|name| file_name(name).to_ascii_lowercase())
                .collect();
            files.sort();
            files.dedup();
            assert_eq!(files.len(), names.len(), "{names:?}");
        }
        assert_eq!(file_name("GitHub"), "mcp-GitHub-b22dd5f2.log");
        assert_eq!(
            file_name(&long).len(),
            "mcp-".len() + 64 + "-00000000.log".len()
        );
    }

    #[tokio::test]
    async fn secrets_are_masked_before_they_reach_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let redactor = Redactor::new().with_secrets(["hunter2-very-secret"]);
        let log = ServerLog::open(dir.path(), "s", redactor).await;
        log.line("connecting with hunter2-very-secret now").await;
        let text = read(&log).await;
        assert!(!text.contains("hunter2-very-secret"), "{text}");
        assert!(text.contains("«REDACTED»"), "{text}");
    }

    #[tokio::test]
    async fn an_overgrown_log_of_earlier_sessions_is_started_over() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp-s.log");
        std::fs::write(&path, vec![b'x'; KEPT_BYTES as usize + 1]).unwrap();
        let log = ServerLog::open(dir.path(), "s", Redactor::new()).await;
        log.line("fresh").await;
        assert_eq!(read(&log).await, "fresh\n");
    }

    #[tokio::test]
    async fn a_session_stops_writing_once_it_filled_its_share() {
        let dir = tempfile::tempdir().unwrap();
        let log = ServerLog::open(dir.path(), "s", Redactor::new()).await;
        let chunk = "y".repeat(1024 * 1024 - 1);
        for _ in 0..4 {
            log.line(&chunk).await;
        }
        log.line("one line too many").await;
        log.line("and another").await;
        let text = read(&log).await;
        assert_eq!(text.len(), SESSION_BYTES + FULL.len());
        assert!(
            text.ends_with(&format!("y\n{FULL}")),
            "{}",
            &text[SESSION_BYTES - 8..]
        );
    }

    #[tokio::test]
    async fn a_log_that_cannot_be_opened_is_done_without() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("not-a-directory");
        std::fs::write(&blocker, "file").unwrap();
        let log = ServerLog::open(&blocker, "s", Redactor::new()).await;
        log.line("nowhere to go").await;
        assert_eq!(log.path(), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_log_is_readable_by_its_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("logs");
        let log = ServerLog::open(&logs, "s", Redactor::new()).await;
        log.line("x").await;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&log.path), 0o600);
        assert_eq!(mode(&logs), 0o700);
    }
}
