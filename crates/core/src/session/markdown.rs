//! A session as a markdown document.
//!
//! The layout is the one 3.x exported. Two things differ: an assistant turn
//! that only called tools is no longer missing (its calls are listed, one
//! line each), and tool output is fenced and cut instead of being poured
//! into the document raw.

use std::collections::HashMap;
use std::fmt::Write as _;

use serde::Deserialize;
use serde_json::Value;

use super::record::{AgentRun, Conversation, GptDoRun, Session, SessionData};
use crate::system::Clock;
use crate::{fence, fsutil};

/// How much of one tool result is shown.
const TOOL_OUTPUT_CHARS: usize = 2_000;
/// How much of one tool call's arguments is shown.
const ARGUMENT_CHARS: usize = 200;

/// A stored message, read only as far as the export needs and without
/// insisting on anything: sessions written by any version must export.
#[derive(Debug, Deserialize)]
pub(super) struct ExportMessage {
    #[serde(default)]
    role: String,
    /// A string, an array of parts, or absent.
    #[serde(default)]
    content: Value,
    #[serde(default)]
    tool_calls: Value,
    #[serde(default)]
    tool_call_id: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

struct ToolCall<'a> {
    id: &'a str,
    name: &'a str,
    arguments: &'a str,
}

impl ExportMessage {
    fn text(&self) -> String {
        match &self.content {
            Value::String(text) => text.clone(),
            Value::Array(parts) => parts
                .iter()
                .map(|part| {
                    part.get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("[image]")
                })
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        }
    }

    fn calls(&self) -> Vec<ToolCall<'_>> {
        fn field<'a>(call: &'a Value, pointer: &str) -> &'a str {
            call.pointer(pointer)
                .and_then(Value::as_str)
                .unwrap_or_default()
        }
        self.tool_calls
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .map(|call| ToolCall {
                id: field(call, "/id"),
                name: field(call, "/function/name"),
                arguments: field(call, "/function/arguments"),
            })
            .collect()
    }
}

pub(super) fn render(session: &Session<ExportMessage>, clock: &Clock) -> String {
    let date = match session.updated_at {
        Some(at) => clock.local(at).rfc1123(),
        None => "unknown".to_string(),
    };
    let name = &session.name;
    let mut out = String::new();
    match &session.data {
        SessionData::Chat(chat) => {
            let _ = write!(out, "# Chat Session: {name}\n\n**Date:** {date}\n\n---\n\n");
            transcript(&mut out, chat, clock);
        }
        SessionData::Code(chat) => {
            let _ = write!(out, "# Code Session: {name}\n\n**Date:** {date}\n\n---\n\n");
            transcript(&mut out, chat, clock);
        }
        SessionData::GptDo(run) => gptdo(&mut out, name, &date, run),
        SessionData::Agent(run) => agent(&mut out, name, &date, run),
    }
    out
}

fn transcript<M>(out: &mut String, chat: &Conversation<M>, clock: &Clock) {
    for entry in &chat.transcript {
        if entry.role == "system" || entry.content.trim().is_empty() {
            continue;
        }
        // 3.x had only the time of day; a session resumed on another day
        // read as one afternoon.
        let when = match entry.created_at {
            Some(at) => clock.local(at).date_and_clock(),
            None => entry.timestamp.clone(),
        };
        if when.is_empty() {
            let _ = write!(out, "### {}\n\n", entry.role);
        } else {
            let _ = write!(out, "### {} \u{2014} {when}\n\n", entry.role);
        }
        let _ = write!(out, "{}\n\n", entry.content);
    }
}

fn gptdo(out: &mut String, name: &str, date: &str, run: &GptDoRun<ExportMessage>) {
    let _ = write!(
        out,
        "# GPTDo Session: {name}\n\n**Date:** {date}\n\n**Request:** {}\n\n**Working Directory:** {}\n\n**Status:** {}\n\n---\n\n",
        run.request,
        run.cwd,
        status(run.completed)
    );
    messages(out, &run.messages);
    summary(out, &run.summary);
}

fn agent(out: &mut String, name: &str, date: &str, run: &AgentRun<ExportMessage>) {
    let _ = write!(
        out,
        "# Agent Session: {name}\n\n**Date:** {date}\n\n**Objective:** {}\n\n**Working Directory:** {}\n\n**Status:** {}\n\n**Steps:** {}\n\n---\n\n",
        run.objective,
        run.cwd,
        status(run.completed),
        run.step_count
    );
    messages(out, &run.messages);
    summary(out, &run.summary);
}

fn status(completed: bool) -> &'static str {
    if completed {
        "completed"
    } else {
        "in progress"
    }
}

fn summary(out: &mut String, summary: &str) {
    if !summary.trim().is_empty() {
        let _ = writeln!(out, "---\n\n**Summary:** {summary}");
    }
}

fn messages(out: &mut String, messages: &[ExportMessage]) {
    let mut tool_names: HashMap<&str, &str> = HashMap::new();
    for message in messages {
        let text = message.text();
        let calls = message.calls();
        if message.role == "system" || (text.trim().is_empty() && calls.is_empty()) {
            continue;
        }
        if message.role == "tool" {
            let tool = message
                .name
                .as_deref()
                .or_else(|| tool_names.get(message.tool_call_id.as_deref()?).copied());
            match tool.filter(|tool| !tool.is_empty()) {
                Some(tool) => {
                    let _ = write!(out, "### tool \u{2014} {tool}\n\n");
                }
                None => out.push_str("### tool\n\n"),
            }
            let shown = fsutil::head_and_tail(text.trim_end(), TOOL_OUTPUT_CHARS, |dropped| {
                format!("\n[... {dropped} characters omitted ...]\n")
            });
            let fence = fence::fence_for([&*shown]);
            let _ = write!(out, "{fence}\n{shown}\n{fence}\n\n");
            continue;
        }
        let _ = write!(out, "### {}\n\n", message.role);
        if !text.trim().is_empty() {
            let _ = write!(out, "{text}\n\n");
        }
        if !calls.is_empty() {
            for call in &calls {
                tool_names.insert(call.id, call.name);
                let arguments = fsutil::head(call.arguments, ARGUMENT_CHARS).replace('\n', " ");
                let cut = if arguments.len() < call.arguments.len() {
                    "..."
                } else {
                    ""
                };
                let _ = writeln!(out, "- called `{}` with `{arguments}{cut}`", call.name);
            }
            out.push('\n');
        }
    }
}
