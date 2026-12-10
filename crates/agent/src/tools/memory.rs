//! `save_memory` and `delete_memory`.
//!
//! What is saved here is put into the system prompt of every later
//! conversation, so a memory change is a change like a file write: refused
//! in plan mode and in read-only sessions, asked about in the default mode.
//! 3.x saved whatever a model sent, in every mode.

use gpterminal_core::memory::{MAX_KEY_CHARS, MAX_VALUE_CHARS, MemoryError};
use serde::Deserialize;
use serde_json::Value;

use super::{Call, Flow, Reply, Tools, blocking, parse};
use crate::approval::{Action, ApprovalRequest, MemoryRequest};

const PLAN_NOTICE: &str = "Memory not changed: plan mode is read-only. It will be changed after \
                           the plan is approved.";

const REJECTION: &str = "Memory change rejected by user.";

#[derive(Deserialize)]
struct SaveArgs {
    key: String,
    value: String,
}

#[derive(Deserialize)]
struct DeleteArgs {
    key: String,
}

impl Tools {
    pub(super) async fn save_memory(&self, arguments: Value, call: &mut Call<'_>) -> Flow {
        self.require_writable("save_memory")?;
        let SaveArgs { key, value } = parse(arguments)?;
        // What the store would refuse is said before the user is asked to
        // approve it.
        let refused = if key.trim().is_empty() {
            Some(MemoryError::EmptyKey)
        } else if key.trim().chars().count() > MAX_KEY_CHARS {
            Some(MemoryError::KeyTooLong {
                length: key.trim().chars().count(),
            })
        } else if value.trim().chars().count() > MAX_VALUE_CHARS {
            Some(MemoryError::ValueTooLong {
                length: value.trim().chars().count(),
            })
        } else {
            None
        };
        if let Some(error) = refused {
            return Err(Reply::error(error));
        }
        self.permit(call, Action::Memory, PLAN_NOTICE, REJECTION, || {
            ApprovalRequest::Memory(MemoryRequest::Save {
                key: key.clone(),
                value: value.clone(),
            })
        })
        .await?;
        let store = self.memory.clone();
        let saved = blocking(move || store.set(&key, &value))
            .await?
            .map_err(Reply::error)?;
        Ok(Reply::ok(format!(
            "Saved memory: {} = {}",
            saved.key, saved.value
        )))
    }

    pub(super) async fn delete_memory(&self, arguments: Value, call: &mut Call<'_>) -> Flow {
        self.require_writable("delete_memory")?;
        let DeleteArgs { key } = parse(arguments)?;
        let not_found = || Reply::ok(format!("Memory not found: {key}"));
        let store = self.memory.clone();
        let known = {
            let key = key.clone();
            blocking(move || store.load().map(|memory| memory.get(&key).is_some()))
                .await?
                .map_err(Reply::error)?
        };
        if !known {
            return Ok(not_found());
        }
        self.permit(call, Action::Memory, PLAN_NOTICE, REJECTION, || {
            ApprovalRequest::Memory(MemoryRequest::Delete { key: key.clone() })
        })
        .await?;
        let store = self.memory.clone();
        let deleted = {
            let key = key.clone();
            blocking(move || store.delete(&key))
                .await?
                .map_err(Reply::error)?
        };
        Ok(match deleted {
            Some(entry) => Reply::ok(format!("Deleted memory: {}", entry.key)),
            None => not_found(),
        })
    }
}
