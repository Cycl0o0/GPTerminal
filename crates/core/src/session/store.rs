//! The directory of saved sessions.
//!
//! A session's identity is its file name. 3.x trusted the `name` inside the
//! JSON when listing, so a copied file appeared twice under one name and a
//! hand-edited name could not be opened; here the embedded name is repaired
//! on load. 3.x also let any command save over a session of another kind
//! (`chat --session build` replaced the gptdo run called `build`); a save
//! is now refused when the file holds another kind.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use serde::de::{DeserializeOwned, IgnoredAny};
use unicode_width::UnicodeWidthChar;

use super::SessionError;
use super::markdown;
use super::name::{normalize_name, stored_name};
use super::raw;
use super::record::{Session, SessionData, SessionKind, TranscriptMessage};
use crate::fsutil::{self, Access};
use crate::paths::Paths;
use crate::system::{Clock, Timestamp, one_line};

/// How old a leftover temporary file must be before it is removed. A
/// writer that is still alive finishes within moments.
const STALE_AFTER: Duration = Duration::from_secs(60 * 60);

/// A session as the list shows it, read without its message history.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionEntry {
    pub name: String,
    pub kind: SessionKind,
    pub updated_at: Option<Timestamp>,
    pub summary: SessionSummary,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SessionSummary {
    /// A chat or code session.
    Conversation {
        /// Transcript entries.
        messages: usize,
        last: Option<TranscriptMessage>,
    },
    GptDo {
        request: String,
        cwd: String,
        auto_approve: bool,
        completed: bool,
        summary: String,
        messages: usize,
    },
    Agent {
        objective: String,
        cwd: String,
        auto_approve: bool,
        completed: bool,
        summary: String,
        step_count: u32,
        messages: usize,
    },
}

/// A file in the sessions directory that is not a usable session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreadableSession {
    pub file_name: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionListing {
    /// Most recently saved first.
    pub entries: Vec<SessionEntry>,
    /// 3.x skipped these without a word.
    pub unreadable: Vec<UnreadableSession>,
}

/// `text` on one line, cut to `max_width` terminal columns with `...`
/// appended when something was cut. Line breaks, escape sequences and every
/// other control character become spaces: a saved message is printed into
/// a table, and must not move the cursor or clear the screen from there.
///
/// 3.x cut at a byte offset and split characters. The cut here falls
/// between characters and never before one that draws in the cell of its
/// predecessor (a combining mark, a variation selector, the parts of an
/// emoji joined by U+200D), so nothing is left half-drawn. Width is summed
/// per character, which takes a joined emoji for wider than a terminal
/// that draws it as one: the preview can come out short, never long.
pub fn preview(text: &str, max_width: usize) -> String {
    const JOINER: char = '\u{200D}';
    let line = one_line(text);
    let mut width = 0;
    let mut cluster_start = 0;
    let mut joined = false;
    for (index, c) in line.char_indices() {
        let columns = c.width().unwrap_or(0);
        if columns > 0 && !joined {
            cluster_start = index;
        }
        width += columns;
        if width > max_width {
            return format!("{}...", &line[..cluster_start]);
        }
        joined = c == JOINER;
    }
    line
}

#[derive(Debug, Clone)]
pub struct SessionStore {
    dir: PathBuf,
    clock: Clock,
}

impl SessionStore {
    pub fn new(paths: &Paths, clock: Clock) -> SessionStore {
        SessionStore {
            dir: paths.sessions_dir(),
            clock,
        }
    }

    fn file(&self, stored: &str) -> PathBuf {
        self.dir.join(format!("{stored}.json"))
    }

    pub fn exists(&self, name: &str) -> Result<bool, SessionError> {
        Ok(self.file(&stored_name(name)?).is_file())
    }

    /// Loads a session of any kind.
    pub fn load<M: DeserializeOwned>(&self, name: &str) -> Result<Session<M>, SessionError> {
        let stored = stored_name(name)?;
        let bytes = self.read(&stored)?;
        parse(&stored, &bytes)
    }

    /// Opens the session a command was told to use with `--session`:
    /// `None` when no such session exists yet, the session when it is of
    /// `kind`, and an error when the name belongs to a session of another
    /// kind or was created under a different name that maps to the same
    /// file.
    ///
    /// A session 3.x wrote does not say which name it was created under.
    /// The first name it is opened by that is not its stored name becomes
    /// that name, recorded by the next save, and from then on other names
    /// that map to the same file are refused as they are for a 4.0
    /// session. Opening it by the stored name claims nothing.
    pub fn open<M: DeserializeOwned>(
        &self,
        name: &str,
        kind: SessionKind,
    ) -> Result<Option<Session<M>>, SessionError> {
        let stored = stored_name(name)?;
        let bytes = match self.read(&stored) {
            Ok(bytes) => bytes,
            Err(SessionError::NotFound { .. }) => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut session: Session<M> = parse(&stored, &bytes)?;
        if session.kind() != kind {
            return Err(SessionError::KindMismatch {
                name: stored,
                existing: session.kind(),
                requested: kind,
            });
        }
        let typed = name.trim();
        match &session.requested_name {
            Some(owner) if owner != typed && typed != stored => {
                return Err(SessionError::NameCollision {
                    requested: typed.to_string(),
                    stored,
                    owner: owner.clone(),
                });
            }
            None if typed != stored => session.requested_name = Some(typed.to_string()),
            _ => {}
        }
        Ok(Some(session))
    }

    /// Writes the session, replacing its file in one step. The stored name
    /// and `updated_at` (and `created_at` for a new file) are set on
    /// `session`.
    ///
    /// Refused when the file exists and holds another kind, or holds a
    /// session created under a different name that maps to the same file.
    /// A file of the same kind that records no such name (one 3.x wrote and
    /// nobody has opened by another name since) is replaced, as 3.x
    /// replaced it: there is no telling whether the two names are one.
    /// Commands that continue a session get it from [`SessionStore::open`]
    /// and save that, which is what gives such a file its name.
    pub fn save<M: Serialize>(&self, session: &mut Session<M>) -> Result<(), SessionError> {
        let stored = stored_name(&session.name)?;
        let existing = match self.read(&stored) {
            Ok(bytes) => Some(parse::<IgnoredAny>(&stored, &bytes)?),
            Err(SessionError::NotFound { .. }) => None,
            Err(error) => return Err(error),
        };
        if let Some(existing) = &existing {
            if existing.kind() != session.kind() {
                return Err(SessionError::KindMismatch {
                    name: stored,
                    existing: existing.kind(),
                    requested: session.kind(),
                });
            }
            // A new session whose name merely maps to the same file as an
            // existing one (`proj/A` and `proj A` are both `proj_A`) must
            // not replace it.
            if let (Some(owner), Some(requested)) =
                (&existing.requested_name, &session.requested_name)
                && owner != requested
                && *requested != stored
            {
                return Err(SessionError::NameCollision {
                    requested: requested.clone(),
                    stored,
                    owner: owner.clone(),
                });
            }
        }
        let now = self.clock.now();
        session.name = stored;
        session.updated_at = Some(now);
        if existing.is_none() && session.created_at.is_none() {
            session.created_at = Some(now);
        }
        let json = serde_json::to_vec_pretty(session).map_err(|error| SessionError::Io {
            action: "save the session",
            source: io::Error::other(error),
        })?;
        fsutil::write_atomic(&self.file(&session.name), &json, Access::Private).map_err(|source| {
            SessionError::Io {
                action: "save the session",
                source,
            }
        })
    }

    /// Every session, newest first, each read without its history, plus
    /// the files that could not be read. Temporary files a crashed writer
    /// left behind are removed on the way.
    pub fn list(&self) -> Result<SessionListing, SessionError> {
        let io_error = |source| SessionError::Io {
            action: "read the sessions directory",
            source,
        };
        let directory = match fs::read_dir(&self.dir) {
            Ok(directory) => directory,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(SessionListing::default());
            }
            Err(error) => return Err(io_error(error)),
        };
        let mut listing = SessionListing::default();
        for item in directory {
            let item = item.map_err(io_error)?;
            let path = item.path();
            let file_name = item.file_name().to_string_lossy().into_owned();
            if path.is_dir() {
                continue;
            }
            if is_temporary(&file_name) {
                self.remove_if_stale(&path);
                continue;
            }
            let Some(stem) = file_name.strip_suffix(".json") else {
                continue;
            };
            let entry = if normalize_name(stem) != stem {
                Err("the file name is not a valid session name".to_string())
            } else {
                fs::read(&path)
                    .map_err(|error| error.to_string())
                    .and_then(|bytes| {
                        serde_json::from_slice::<Session<IgnoredAny>>(&bytes)
                            .map_err(|error| error.to_string())
                    })
            };
            match entry {
                Ok(session) => listing.entries.push(entry_of(stem, session)),
                Err(reason) => listing
                    .unreadable
                    .push(UnreadableSession { file_name, reason }),
            }
        }
        listing.entries.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.name.cmp(&b.name))
        });
        listing
            .unreadable
            .sort_by(|a, b| a.file_name.cmp(&b.file_name));
        Ok(listing)
    }

    /// Gives a session another name. Nothing is touched unless the session
    /// exists and loads and the new name is free. The file keeps every
    /// byte except the two names in it: `updated_at` stays what it was, so
    /// the session keeps its place in the list, and members this build does
    /// not know are neither dropped nor rewritten.
    pub fn rename(&self, old: &str, new: &str) -> Result<(), SessionError> {
        let old_stored = stored_name(old)?;
        let new_stored = stored_name(new)?;
        let text = self.read_text(&old_stored)?;
        parse::<IgnoredAny>(&old_stored, text.as_bytes())?;
        if old_stored == new_stored {
            return Ok(());
        }
        let io_error = |source| SessionError::Io {
            action: "rename the session",
            source,
        };
        let typed = new.trim();
        let json = raw::with_strings(&text, &[("name", &new_stored), ("requested_name", typed)])
            // The edit is made in the text, so what it produced is read
            // back before anything is written.
            .filter(|json| {
                serde_json::from_str::<Session<IgnoredAny>>(json).is_ok_and(|renamed| {
                    renamed.name == new_stored && renamed.requested_name.as_deref() == Some(typed)
                })
            })
            .ok_or_else(|| {
                io_error(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the name inside the session file could not be replaced",
                ))
            })?
            .into_bytes();

        let old_path = self.file(&old_stored);
        let new_path = self.file(&new_stored);
        if same_file(&old_path, &new_path) {
            // `foo` to `Foo` where file names ignore case: there is one
            // file, and 3.x refused with "already exists".
            fsutil::write_atomic(&old_path, &json, Access::Private).map_err(io_error)?;
            return fs::rename(&old_path, &new_path).map_err(io_error);
        }
        // The new file appears complete or not at all, and never in place
        // of another session: 3.x checked for the target and then renamed
        // over whatever was there by then.
        let mut temp = tempfile::Builder::new()
            .prefix(".tmp-")
            .tempfile_in(&self.dir)
            .map_err(io_error)?;
        temp.write_all(&json).map_err(io_error)?;
        temp.as_file().sync_all().map_err(io_error)?;
        temp.persist_noclobber(&new_path).map_err(|error| {
            if error.error.kind() == io::ErrorKind::AlreadyExists {
                SessionError::Exists {
                    name: new_stored.clone(),
                }
            } else {
                io_error(error.error)
            }
        })?;
        fs::remove_file(&old_path).map_err(io_error)
    }

    pub fn delete(&self, name: &str) -> Result<(), SessionError> {
        let stored = stored_name(name)?;
        match fs::remove_file(self.file(&stored)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                Err(SessionError::NotFound { name: stored })
            }
            Err(source) => Err(SessionError::Io {
                action: "delete the session",
                source,
            }),
        }
    }

    /// The session file's text exactly as it is on disk, for
    /// `sessions show --json` and `resume --export`.
    pub fn read_raw(&self, name: &str) -> Result<String, SessionError> {
        self.read_text(&stored_name(name)?)
    }

    /// The session as a readable markdown document.
    pub fn export_markdown(&self, name: &str) -> Result<String, SessionError> {
        let stored = stored_name(name)?;
        let session = parse(&stored, &self.read(&stored)?)?;
        Ok(markdown::render(&session, &self.clock))
    }

    fn read_text(&self, stored: &str) -> Result<String, SessionError> {
        String::from_utf8(self.read(stored)?).map_err(|error| SessionError::Corrupt {
            name: stored.to_string(),
            reason: error.to_string(),
        })
    }

    fn read(&self, stored: &str) -> Result<Vec<u8>, SessionError> {
        match fs::read(self.file(stored)) {
            Ok(bytes) => Ok(bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Err(SessionError::NotFound {
                name: stored.to_string(),
            }),
            Err(source) => Err(SessionError::Io {
                action: "read the session",
                source,
            }),
        }
    }

    fn remove_if_stale(&self, path: &Path) {
        let modified = fs::metadata(path)
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(Timestamp::from_system_time);
        if modified.is_some_and(|modified| self.clock.now().since(modified) > STALE_AFTER) {
            let _ = fs::remove_file(path);
        }
    }
}

fn parse<M: DeserializeOwned>(stored: &str, bytes: &[u8]) -> Result<Session<M>, SessionError> {
    let mut session: Session<M> =
        serde_json::from_slice(bytes).map_err(|error| SessionError::Corrupt {
            name: stored.to_string(),
            reason: error.to_string(),
        })?;
    session.name = stored.to_string();
    Ok(session)
}

/// What 3.x (`.session-*.tmp`) and this version (`.tmp-*`) call the file a
/// save is written to before it is renamed into place.
fn is_temporary(file_name: &str) -> bool {
    file_name.starts_with(".tmp-")
        || (file_name.starts_with(".session-") && file_name.ends_with(".tmp"))
}

/// Whether two paths name one existing file, as two spellings do on a file
/// system that ignores case.
fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn entry_of(stem: &str, session: Session<IgnoredAny>) -> SessionEntry {
    let kind = session.kind();
    let summary = match session.data {
        SessionData::Chat(chat) | SessionData::Code(chat) => SessionSummary::Conversation {
            messages: chat.transcript.len(),
            last: chat.transcript.into_iter().next_back(),
        },
        SessionData::GptDo(run) => SessionSummary::GptDo {
            request: run.request,
            cwd: run.cwd,
            auto_approve: run.auto_approve,
            completed: run.completed,
            summary: run.summary,
            messages: run.messages.len(),
        },
        SessionData::Agent(run) => SessionSummary::Agent {
            objective: run.objective,
            cwd: run.cwd,
            auto_approve: run.auto_approve,
            completed: run.completed,
            summary: run.summary,
            step_count: run.step_count,
            messages: run.messages.len(),
        },
    };
    SessionEntry {
        name: stem.to_string(),
        kind,
        updated_at: session.updated_at,
        summary,
    }
}
