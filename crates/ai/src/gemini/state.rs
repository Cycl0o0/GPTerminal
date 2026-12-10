//! What a model turn needs back that its text and tool calls do not hold.
//!
//! Gemini attaches opaque thought signatures to individual parts of a turn
//! and wants each one back on the part it came with, and it names its
//! function calls with ids the answers must repeat. The message model keeps
//! a turn as one string of text and a list of calls, so this records the
//! parts in the order they arrived: how long each run of text is, which call
//! stands where, and the signature and id of each. The text and the
//! arguments are not stored here. They are sent from the message, after
//! redaction.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct TurnState {
    pub(super) parts: Vec<PartState>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PartState {
    /// Visible text, `bytes` long in the text of the turn.
    Text {
        bytes: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    Call {
        /// The id Gemini gave the call. Without one (Gemini 2.5) the call is
        /// known by its position, and the id the turn is stored with was
        /// made up on this side and is not sent back.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
}

impl TurnState {
    /// `None` for data this version does not write.
    pub(super) fn read(data: &Value) -> Option<TurnState> {
        TurnState::deserialize(data).ok()
    }

    /// Streamed text arrives in fragments that mean nothing; they are joined
    /// into one run. A fragment with a signature stays a part of its own,
    /// and so does what follows it: the API forbids merging a signed part
    /// with an unsigned one.
    pub(super) fn push_text(&mut self, bytes: usize, signature: Option<String>) {
        match self.parts.last_mut() {
            Some(PartState::Text {
                bytes: run,
                signature: None,
            }) if signature.is_none() => *run += bytes,
            _ if bytes == 0 && signature.is_none() => {}
            _ => self.parts.push(PartState::Text { bytes, signature }),
        }
    }

    pub(super) fn push_call(&mut self, id: Option<String>, signature: Option<String>) {
        self.parts.push(PartState::Call { id, signature });
    }

    /// A turn of plain text is replayed from its message alone.
    pub(super) fn is_needed(&self) -> bool {
        self.parts.iter().any(|part| match part {
            PartState::Text { signature, .. } => signature.is_some(),
            PartState::Call { .. } => true,
        })
    }

    pub(super) fn calls(&self) -> usize {
        self.parts
            .iter()
            .filter(|part| matches!(part, PartState::Call { .. }))
            .count()
    }

    /// Whether the text runs recorded here cut `text` exactly: nothing
    /// changed it since it arrived (redaction does when it masks a secret).
    pub(super) fn splits(&self, text: &str) -> bool {
        let mut end = 0usize;
        for part in &self.parts {
            if let PartState::Text { bytes, .. } = part {
                let Some(next) = end.checked_add(*bytes) else {
                    return false;
                };
                if !text.is_char_boundary(next) {
                    return false;
                }
                end = next;
            }
        }
        end == text.len()
    }
}
