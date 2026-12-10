//! The requests that are answered from the settings and the saved sessions:
//! what `result.data` holds for each of them.

use gpterminal_agent::engine::ResumeError;
use gpterminal_core::session::{SessionData, SessionStore, SessionSummary, preview};
use gpterminal_core::settings::{KeyKind, Saved, SettingsStore, Source};
use gpterminal_core::{Failure, Redactor, Settings};
use serde::de::IgnoredAny;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::context::Ctx;
use crate::report;

/// The `updated_at` of a session whose file records no time.
const ZERO_TIME: &str = "0001-01-01T00:00:00Z";

/// How wide the preview of a session's last message is, as in 3.x.
const PREVIEW_WIDTH: usize = 90;

/// `{key, value}` for the setting in force, under its registry name. A
/// secret is masked and a setting without a value is the empty string.
pub fn config_get(settings: &Settings, key: &str) -> Result<Value, Failure> {
    let entry = settings.entry(key)?;
    Ok(json!({
        "key": entry.key.name,
        "value": entry.value.unwrap_or_default(),
    }))
}

/// Every setting in registry order. `desc`, `enum`, `key` and `value` are
/// what 3.x listed; `secret` and `source` are what `config list --json`
/// adds to the same four.
pub fn config_list(settings: &Settings) -> Value {
    settings
        .entries()
        .into_iter()
        .map(|entry| {
            let choices = entry.key.choices();
            json!({
                "desc": entry.key.description,
                "enum": (!choices.is_empty()).then_some(choices),
                "key": entry.key.name,
                "secret": entry.key.is_secret(),
                "source": source_name(entry.source),
                "value": entry.value.unwrap_or_default(),
            })
        })
        .collect()
}

/// Where a value comes from, spelled as `config list --json` spells it.
fn source_name(source: Source) -> String {
    match source {
        Source::Default => "default".to_owned(),
        Source::File => "file".to_owned(),
        Source::Env(variable) => format!("env:{variable}"),
        Source::Flag => "flag".to_owned(),
        Source::Session => "session".to_owned(),
    }
}

/// Validates and stores a value. What comes back is what was stored, under
/// the registry name of the key, in the form that may be shown: 3.x echoed
/// the request, secret included.
pub fn config_set(store: &SettingsStore, key: &str, value: &str) -> Result<Saved, Failure> {
    let mut saved = store.set(key, value)?;
    let is_url = gpterminal_core::settings::lookup(saved.key)
        .is_some_and(|definition| matches!(definition.kind, KeyKind::Url { .. }));
    if is_url {
        saved.display = Redactor::new().redact_url(&saved.display);
    }
    Ok(saved)
}

/// The saved sessions, newest first, and a line for each file that could
/// not be read.
pub fn sessions_list(
    store: &SessionStore,
    redactor: &Redactor,
) -> Result<(Value, Vec<String>), Failure> {
    let listing = store.list()?;
    let sessions = listing
        .entries
        .iter()
        .map(|entry| {
            let (messages, shown) = match &entry.summary {
                SessionSummary::Conversation { messages, last } => (
                    *messages,
                    last.as_ref().map(|message| message.content.as_str()),
                ),
                SessionSummary::GptDo {
                    messages, request, ..
                } => (*messages, Some(request.as_str())),
                SessionSummary::Agent {
                    messages,
                    objective,
                    ..
                } => (*messages, Some(objective.as_str())),
            };
            json!({
                "kind": entry.kind.as_str(),
                "messages": messages,
                "name": entry.name,
                "preview": shown
                    .map(|text| preview(&redactor.redact(text), PREVIEW_WIDTH))
                    .unwrap_or_default(),
                // A file with no time is reported at Go's zero time, as 3.x
                // did, so that a client parsing the field as a date can.
                "updated_at": entry
                    .updated_at
                    .map_or_else(|| ZERO_TIME.to_owned(), |at| at.rfc3339_seconds()),
            })
        })
        .collect();
    let unreadable = listing
        .unreadable
        .iter()
        .map(|file| {
            format!(
                "the session file {} cannot be read: {}",
                file.file_name, file.reason
            )
        })
        .collect();
    Ok((sessions, unreadable))
}

/// Checks that `name` is a saved conversation the next prompt can continue
/// and says how much of it there is.
pub fn session_resume(store: &SessionStore, name: &str) -> Result<Value, Failure> {
    let session = store.load::<IgnoredAny>(name)?;
    let kind = session.kind();
    match session.data {
        SessionData::Chat(conversation) | SessionData::Code(conversation) => Ok(json!({
            "kind": kind.as_str(),
            "messages": conversation.transcript.len(),
            "session": name,
        })),
        SessionData::GptDo(_) | SessionData::Agent(_) => Err(ResumeError::WrongKind {
            name: session.name,
            kind,
            wanted: "a conversation",
        }
        .into()),
    }
}

/// The model ids the provider in force offers.
pub async fn models_list(ctx: &Ctx, cancel: &CancellationToken) -> Result<Value, Failure> {
    let client = ctx.client().map_err(report::failure_of)?;
    let models = client.list_models(cancel).await?;
    Ok(json!(models))
}
