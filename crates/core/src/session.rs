//! Saved sessions: one JSON file per named conversation or run under
//! `sessions/` in the state directory, readable and writable both ways
//! with 3.x.

mod markdown;
mod name;
mod raw;
mod record;
mod store;

use std::io;

use crate::error::Explain;

pub use name::{normalize_name, stored_name};
pub use record::{
    AgentRun, Conversation, GptDoRun, PlanStatus, PlanStep, SCHEMA_VERSION, Session, SessionData,
    SessionKind, TranscriptMessage,
};
pub use store::{
    SessionEntry, SessionListing, SessionStore, SessionSummary, UnreadableSession, preview,
};

/// Messages name the session, never its path: serve mode forwards them to
/// GUI clients.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("session name cannot be empty")]
    EmptyName,
    #[error("session name \"{name}\" is reserved by Windows")]
    ReservedName { name: String },
    #[error("session \"{name}\" not found")]
    NotFound { name: String },
    #[error("session \"{name}\" cannot be read: {reason}")]
    Corrupt { name: String, reason: String },
    #[error(
        "session \"{name}\" is {} session, not {} session",
        existing.with_article(),
        requested.with_article()
    )]
    KindMismatch {
        name: String,
        existing: SessionKind,
        requested: SessionKind,
    },
    #[error("session \"{name}\" already exists")]
    Exists { name: String },
    #[error(
        "\"{requested}\" would be stored as \"{stored}\", which already holds the session \"{owner}\""
    )]
    NameCollision {
        requested: String,
        stored: String,
        owner: String,
    },
    #[error("cannot {action}: {source}")]
    Io {
        action: &'static str,
        source: io::Error,
    },
}

impl Explain for SessionError {
    fn hint(&self) -> Option<String> {
        match self {
            SessionError::NotFound { .. } => {
                Some("list saved sessions with `gpterminal sessions`".to_string())
            }
            SessionError::Corrupt { name, .. } => Some(format!(
                "the file is left as it is; `gpterminal sessions delete {name}` removes it"
            )),
            SessionError::KindMismatch { name, .. } => Some(format!(
                "use another name, or remove the old session with `gpterminal sessions delete {name}`"
            )),
            SessionError::Exists { .. } => Some("choose another name".to_string()),
            SessionError::NameCollision { stored, .. } => Some(format!(
                "use `{stored}` to reach that session, or choose another name"
            )),
            SessionError::EmptyName => Some("use letters, digits, `.`, `_` or `-`".to_string()),
            SessionError::ReservedName { .. } | SessionError::Io { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests;
