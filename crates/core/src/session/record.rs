//! A saved session and its JSON.
//!
//! The file is the one 3.x wrote: `kind`, `name`, `updated_at` and one of
//! `chat`, `gptdo`, `agent`, with messages in OpenAI chat shape. 4.0 adds
//! `schema_version`, `created_at`, `requested_name`, `openclaw_session_key`
//! and a full timestamp per transcript entry; 3.x ignores all of them.
//!
//! The message type is a parameter because this crate sits below the one
//! that defines messages. Whatever serialises to the 3.x message JSON fits;
//! listing uses a type that skips messages altogether.

use std::fmt;

use serde::de::{DeserializeOwned, Error as _};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::name::normalize_name;
use crate::system::{Clock, Timestamp, lenient_timestamp};

/// The version of the session file layout this build writes.
pub const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionKind {
    Chat,
    GptDo,
    Agent,
    Code,
}

impl SessionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SessionKind::Chat => "chat",
            SessionKind::GptDo => "gptdo",
            SessionKind::Agent => "agent",
            SessionKind::Code => "code",
        }
    }

    pub fn parse(text: &str) -> Option<SessionKind> {
        match text {
            "chat" => Some(SessionKind::Chat),
            "gptdo" => Some(SessionKind::GptDo),
            "agent" => Some(SessionKind::Agent),
            "code" => Some(SessionKind::Code),
            _ => None,
        }
    }

    /// `a chat`, `an agent`: the kind as it reads in a sentence.
    pub(super) fn with_article(self) -> &'static str {
        match self {
            SessionKind::Chat => "a chat",
            SessionKind::GptDo => "a gptdo",
            SessionKind::Agent => "an agent",
            SessionKind::Code => "a code",
        }
    }
}

impl fmt::Display for SessionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One saved session. `M` is the message type of its history.
#[derive(Debug, Clone, PartialEq)]
pub struct Session<M> {
    /// The stored name: the file is `<name>.json`. On load this is always
    /// the file's name, whatever the JSON says.
    pub name: String,
    /// Set by every save.
    pub updated_at: Option<Timestamp>,
    /// Set by the save that creates the file; absent in 3.x files.
    pub created_at: Option<Timestamp>,
    /// The name as the user typed it when the session was created, kept to
    /// notice a different name that is stored under the same file.
    pub requested_name: Option<String>,
    /// The conversation's key on an OpenClaw gateway, so that a resumed
    /// session reaches the same remote conversation.
    pub openclaw_session_key: Option<String>,
    pub data: SessionData<M>,
}

/// What a session holds. The variant is its kind, so a `gptdo` record
/// cannot carry a chat.
#[derive(Debug, Clone, PartialEq)]
pub enum SessionData<M> {
    Chat(Conversation<M>),
    Code(Conversation<M>),
    GptDo(GptDoRun<M>),
    Agent(AgentRun<M>),
}

impl<M> SessionData<M> {
    pub fn kind(&self) -> SessionKind {
        match self {
            SessionData::Chat(_) => SessionKind::Chat,
            SessionData::Code(_) => SessionKind::Code,
            SessionData::GptDo(_) => SessionKind::GptDo,
            SessionData::Agent(_) => SessionKind::Agent,
        }
    }
}

impl<M> Session<M> {
    /// A session that has not been saved yet. `name` is what the user
    /// typed; the stored name is derived from it.
    pub fn new(name: &str, data: SessionData<M>) -> Session<M> {
        Session {
            name: normalize_name(name),
            updated_at: None,
            created_at: None,
            requested_name: Some(name.trim().to_string()),
            openclaw_session_key: None,
            data,
        }
    }

    pub fn kind(&self) -> SessionKind {
        self.data.kind()
    }
}

/// A chat or code session: what was shown, and what the model is sent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(bound(deserialize = "M: Deserialize<'de>"))]
pub struct Conversation<M> {
    /// One entry per user prompt and per finished assistant turn.
    #[serde(default, deserialize_with = "null_as_empty")]
    pub transcript: Vec<TranscriptMessage>,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub history: Vec<M>,
}

impl<M> Default for Conversation<M> {
    fn default() -> Self {
        Conversation {
            transcript: Vec::new(),
            history: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptMessage {
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub content: String,
    /// Local `HH:MM`, the only time 3.x kept; possibly empty.
    #[serde(default)]
    pub timestamp: String,
    #[serde(
        default,
        deserialize_with = "lenient_timestamp",
        skip_serializing_if = "Option::is_none"
    )]
    pub created_at: Option<Timestamp>,
}

impl TranscriptMessage {
    /// An entry stamped with the current time, in both forms.
    pub fn new(role: &str, content: impl Into<String>, clock: &Clock) -> TranscriptMessage {
        let now = clock.now();
        TranscriptMessage {
            role: role.to_string(),
            content: content.into(),
            timestamp: clock.local(now).clock(),
            created_at: Some(now),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(bound(deserialize = "M: Deserialize<'de>"))]
pub struct GptDoRun<M> {
    #[serde(default)]
    pub request: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub messages: Vec<M>,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub auto_approve: bool,
    #[serde(default)]
    pub completed: bool,
    #[serde(default)]
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(bound(deserialize = "M: Deserialize<'de>"))]
pub struct AgentRun<M> {
    #[serde(default)]
    pub objective: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub messages: Vec<M>,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub auto_approve: bool,
    #[serde(default)]
    pub completed: bool,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub step_count: u32,
    #[serde(
        default,
        deserialize_with = "null_as_empty",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub plan: Vec<PlanStep>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub plan_approved: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
    #[serde(default, deserialize_with = "lenient_status")]
    pub status: PlanStatus,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanStatus {
    #[default]
    Pending,
    InProgress,
    Done,
    Skipped,
}

/// A status this build does not know reads as pending instead of making
/// the session unloadable.
fn lenient_status<'de, D: Deserializer<'de>>(deserializer: D) -> Result<PlanStatus, D::Error> {
    let text = Option::<String>::deserialize(deserializer)?;
    Ok(match text.as_deref() {
        Some("in_progress") => PlanStatus::InProgress,
        Some("done") => PlanStatus::Done,
        Some("skipped") => PlanStatus::Skipped,
        _ => PlanStatus::Pending,
    })
}

/// Go writes a nil slice as `null`: serve mode saved `"transcript": null`,
/// and a fresh session has `"history": null`.
fn null_as_empty<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(deserializer)?.unwrap_or_default())
}

/// The file's top level, in the order it is written.
#[derive(Serialize)]
struct Written<'a, M> {
    kind: &'static str,
    name: &'a str,
    updated_at: Option<Timestamp>,
    schema_version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    created_at: Option<Timestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    requested_name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    openclaw_session_key: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    chat: Option<&'a Conversation<M>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    gptdo: Option<&'a GptDoRun<M>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent: Option<&'a AgentRun<M>>,
}

impl<M: Serialize> Serialize for Session<M> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let (chat, gptdo, agent) = match &self.data {
            SessionData::Chat(chat) | SessionData::Code(chat) => (Some(chat), None, None),
            SessionData::GptDo(run) => (None, Some(run), None),
            SessionData::Agent(run) => (None, None, Some(run)),
        };
        Written {
            kind: self.kind().as_str(),
            name: &self.name,
            updated_at: self.updated_at,
            schema_version: SCHEMA_VERSION,
            created_at: self.created_at,
            requested_name: self.requested_name.as_deref(),
            openclaw_session_key: self.openclaw_session_key.as_deref(),
            chat,
            gptdo,
            agent,
        }
        .serialize(serializer)
    }
}

#[derive(Deserialize)]
#[serde(bound(deserialize = "M: Deserialize<'de>"))]
struct Read<M> {
    #[serde(default)]
    kind: String,
    #[serde(default)]
    name: String,
    #[serde(default, deserialize_with = "lenient_timestamp")]
    updated_at: Option<Timestamp>,
    #[serde(default, deserialize_with = "lenient_timestamp")]
    created_at: Option<Timestamp>,
    #[serde(default)]
    requested_name: Option<String>,
    #[serde(default)]
    openclaw_session_key: Option<String>,
    #[serde(default)]
    chat: Option<Conversation<M>>,
    #[serde(default)]
    gptdo: Option<GptDoRun<M>>,
    #[serde(default)]
    agent: Option<AgentRun<M>>,
}

impl<'de, M: DeserializeOwned> Deserialize<'de> for Session<M> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let read = Read::<M>::deserialize(deserializer)?;
        let kind = SessionKind::parse(&read.kind).ok_or_else(|| {
            D::Error::custom(format!("unsupported session kind \"{}\"", read.kind))
        })?;
        let missing = || D::Error::custom(format!("the {kind} session has no `{kind}` data"));
        let data = match kind {
            // 3.x treated a chat record without its `chat` object as a
            // fresh conversation.
            SessionKind::Chat => SessionData::Chat(read.chat.unwrap_or_default()),
            SessionKind::Code => SessionData::Code(read.chat.unwrap_or_default()),
            SessionKind::GptDo => SessionData::GptDo(read.gptdo.ok_or_else(missing)?),
            SessionKind::Agent => SessionData::Agent(read.agent.ok_or_else(missing)?),
        };
        Ok(Session {
            name: read.name,
            updated_at: read.updated_at,
            created_at: read.created_at,
            requested_name: read.requested_name,
            openclaw_session_key: read.openclaw_session_key,
            data,
        })
    }
}
