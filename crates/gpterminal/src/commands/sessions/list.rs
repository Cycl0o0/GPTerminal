//! The table of saved sessions, newest first, and its JSON form.

use std::process::ExitCode;

use gpterminal_core::session::{SessionEntry, SessionSummary, preview};
use gpterminal_core::{Clock, Redactor, SessionStore};
use gpterminal_ui::components::{Status, Table};
use gpterminal_ui::units::counted;
use serde::Serialize;

use crate::context::Ctx;

/// The width a message, request or objective is cut to in the list. It is
/// the 90 that 3.x cut at, counted in terminal columns instead of bytes.
const PREVIEW_WIDTH: usize = 90;

pub(super) fn run(ctx: &Ctx, store: &SessionStore, json: bool) -> anyhow::Result<ExitCode> {
    let listing = store.list()?;
    let out = ctx.term.out();
    let err = ctx.term.err();
    if json {
        let listed: Vec<Listed> = listing
            .entries
            .iter()
            .map(|entry| Listed::of(entry, &ctx.redactor))
            .collect();
        crate::json::print(&out, &listed)?;
    } else if listing.entries.is_empty() {
        err.show(&Status::info("no saved sessions"))?;
    } else {
        out.show(&table(&listing.entries, &ctx.clock, out.glyphs().info))?;
    }
    // 3.x left these out of the list without a word.
    for file in &listing.unreadable {
        err.show(&Status::caution(format!(
            "cannot read {}: {}",
            file.file_name, file.reason
        )))?;
    }
    Ok(ExitCode::SUCCESS)
}

pub(super) fn table(entries: &[SessionEntry], clock: &Clock, separator: &str) -> Table {
    // The name is what `resume`, `abort` and `sessions show` take, so it is
    // never cut, and neither are the short kind and date beside it.
    let mut table = Table::new(["name", "kind", "updated", "detail"]).whole([0, 1, 2]);
    for entry in entries {
        let updated = entry
            .updated_at
            .map_or_else(|| "-".to_string(), |at| clock.local(at).date_and_clock());
        table.row([
            entry.name.clone(),
            entry.kind.to_string(),
            updated,
            detail(&entry.summary, separator),
        ]);
    }
    table
}

/// `14 messages · <the last one>` for a conversation; state, steps and what
/// was asked for a run. 3.x showed nothing at all for an agent session.
fn detail(summary: &SessionSummary, separator: &str) -> String {
    let (facts, text) = match summary {
        SessionSummary::Conversation { messages, last } => (
            counted(*messages, "message", "messages"),
            last.as_ref().map(|last| last.content.as_str()),
        ),
        SessionSummary::GptDo { completed, .. } => {
            (state(*completed).to_string(), Some(subject(summary)))
        }
        SessionSummary::Agent {
            completed,
            step_count,
            ..
        } => (
            format!(
                "{}, {}",
                state(*completed),
                counted(
                    usize::try_from(*step_count).unwrap_or(usize::MAX),
                    "step",
                    "steps"
                )
            ),
            Some(subject(summary)),
        ),
    };
    match text.map(|text| preview(text, PREVIEW_WIDTH)) {
        Some(text) if !text.is_empty() => format!("{facts} {separator} {text}"),
        _ => facts,
    }
}

pub(super) fn state(completed: bool) -> &'static str {
    if completed {
        "completed"
    } else {
        "in progress"
    }
}

/// What a run was asked to do; its closing summary when the request was not
/// recorded.
fn subject(summary: &SessionSummary) -> &str {
    let (asked, concluded) = match summary {
        SessionSummary::GptDo {
            request, summary, ..
        } => (request, summary),
        SessionSummary::Agent {
            objective, summary, ..
        } => (objective, summary),
        SessionSummary::Conversation { .. } => return "",
    };
    if asked.trim().is_empty() {
        concluded
    } else {
        asked
    }
}

/// A session in `sessions --json`. `name`, `kind`, `updated_at`, `messages`
/// and `preview` are the fields GUI clients know from the serve protocol's
/// `sessions_list`; `completed` and `steps` are additions for runs.
#[derive(Debug, Serialize)]
struct Listed {
    name: String,
    kind: &'static str,
    /// RFC 3339 to the second; `null` for a file that records no time.
    updated_at: Option<String>,
    /// Transcript entries of a conversation, stored messages of a run.
    messages: usize,
    /// The last message of a conversation, what a run was asked to do. A
    /// report may be pasted anywhere, so credentials in it are masked.
    preview: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    completed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    steps: Option<u32>,
}

impl Listed {
    fn of(entry: &SessionEntry, redactor: &Redactor) -> Listed {
        let (messages, text, completed, steps) = match &entry.summary {
            SessionSummary::Conversation { messages, last } => (
                *messages,
                last.as_ref().map_or("", |last| last.content.as_str()),
                None,
                None,
            ),
            SessionSummary::GptDo {
                messages,
                completed,
                ..
            } => (*messages, subject(&entry.summary), Some(*completed), None),
            SessionSummary::Agent {
                messages,
                completed,
                step_count,
                ..
            } => (
                *messages,
                subject(&entry.summary),
                Some(*completed),
                Some(*step_count),
            ),
        };
        Listed {
            name: entry.name.clone(),
            kind: entry.kind.as_str(),
            updated_at: entry.updated_at.map(|at| at.rfc3339_seconds()),
            messages,
            preview: redactor.redact(&preview(text, PREVIEW_WIDTH)).into_owned(),
            completed,
            steps,
        }
    }
}
