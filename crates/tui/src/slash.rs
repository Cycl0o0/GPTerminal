//! What the slash commands of a conversation do, for both front ends: the
//! full-screen UI of this crate and the inline REPL of the command crate.
//!
//! The catalog and the reading of a line are `gpterminal_agent::slash`'s.
//! Here a command is carried out against the engine, the project or the
//! desktop, and what came of it is returned as components that each front
//! end places its own way: the full-screen UI in its transcript, the REPL
//! in the terminal's scrollback. When a command runs (off the UI's task,
//! under a spinner), what is asked before it, and what is kept after it
//! stay with the front end. The prompt's input history is here too, as
//! both front ends read and write the one file.

use std::path::PathBuf;
use std::time::Duration;

use gpterminal_agent::engine::{Engine, SaveError};
use gpterminal_agent::mcp::{ServerState, ServerStatus};
use gpterminal_agent::slash::CATALOG;
use gpterminal_agent::snapshot::Undo;
use gpterminal_core::session::normalize_name;
use gpterminal_core::settings::{ApprovalMode, Effort};
use gpterminal_core::{Clock, SessionStore, suggest};
use gpterminal_ui::components::{ErrorBlock, KeyValues, Status, Table};
use gpterminal_ui::diff::FileDiff;

use gpterminal_ui::units;

pub mod attachment;
pub mod clipboard;
pub mod git;
pub mod history;

#[cfg(test)]
mod tests;

/// What every front end says when the provider runs an agent of its own
/// (OpenClaw), which approval modes do not constrain.
pub const REMOTE_AGENT: &str =
    "this provider runs its own agent: approval modes do not constrain it";

/// How long the provider may take to list its models for `/model <id>`:
/// the limit of the quickest one-shot commands, such as `suggest`.
pub const MODELS_DEADLINE: Duration = Duration::from_secs(20);

/// Model ids an error names before it says how many more there are.
const MODELS_NAMED: usize = 40;

/// One thing a command shows.
#[derive(Debug, Clone)]
pub enum Shown {
    Status(Status),
    Failure(ErrorBlock),
    Table(Table),
    KeyValues(KeyValues),
    /// The project's own text, git's, kept in its columns.
    Output(String),
    Diff(Vec<FileDiff>),
}

/// The commands that read or change the engine and are done at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Immediate {
    /// Says which model the conversation runs on.
    Model,
    Effort(Option<Effort>),
    Approval(Option<ApprovalMode>),
    Tokens,
    Undo,
}

/// What an [`Immediate`] command came to.
#[derive(Debug)]
pub struct Done {
    pub shown: Vec<Shown>,
    /// The conversation changed and is to be kept again.
    pub changed: bool,
}

/// Carries out `command` against `engine`.
pub fn against_engine(engine: &mut Engine, command: Immediate) -> Done {
    let info = |text: String| Shown::Status(Status::info(text));
    let done = |text: String| Shown::Status(Status::success(text));
    let unchanged = |shown| Done {
        shown,
        changed: false,
    };
    match command {
        Immediate::Model => unchanged(vec![info(format!(
            "model {} ({})",
            engine.settings().model(),
            engine.provider().as_str()
        ))]),
        Immediate::Effort(None) => unchanged(vec![info(format!(
            "effort {}",
            engine.settings().effort().as_str()
        ))]),
        Immediate::Effort(Some(effort)) => {
            engine.set_effort(effort);
            let effort = effort.as_str();
            unchanged(vec![
                done(format!("effort set to {effort} for this session")),
                info(format!(
                    "`gpterminal config set effort {effort}` makes it the default"
                )),
            ])
        }
        Immediate::Approval(None) => {
            let mode = engine.settings().approval_mode();
            unchanged(vec![info(format!(
                "approval mode {}: {}",
                mode.as_str(),
                what_runs_unasked(mode)
            ))])
        }
        Immediate::Approval(Some(mode)) => {
            engine.set_approval_mode(mode);
            let name = mode.as_str();
            let mut shown = vec![
                done(format!(
                    "approval mode set to {name} for this session: {}",
                    what_runs_unasked(mode)
                )),
                info(format!(
                    "`gpterminal config set approval_mode {name}` makes it the default"
                )),
            ];
            if engine.runs_own_tools() {
                shown.push(Shown::Status(Status::caution(REMOTE_AGENT)));
            }
            unchanged(shown)
        }
        Immediate::Tokens => unchanged(vec![Shown::KeyValues(tokens(engine))]),
        Immediate::Undo => match engine.undo() {
            Ok(Undo::Restored(restored)) if restored.is_empty() => unchanged(vec![info(
                "nothing to undo: the assistant has written no file".to_owned(),
            )]),
            Ok(Undo::Changed(changed)) => {
                let (them, were, they_are) = if changed.len() == 1 {
                    ("it", "was", "it is")
                } else {
                    ("them", "were", "they are")
                };
                unchanged(vec![Shown::Status(Status::caution(format!(
                    "nothing was undone: {} changed after the assistant wrote {them}, and {were} \
                     left as {they_are}",
                    joined(&changed)
                )))])
            }
            Ok(Undo::Restored(restored)) => Done {
                shown: vec![done(format!(
                    "put back {}: {}",
                    units::counted(restored.len(), "file", "files"),
                    joined(&restored)
                ))],
                changed: true,
            },
            Err(error) => unchanged(vec![Shown::Failure(ErrorBlock::new(format!(
                "the files could not be put back: {error}"
            )))]),
        },
    }
}

fn joined(paths: &[PathBuf]) -> String {
    let shown: Vec<String> = paths
        .iter()
        .map(|path| path.display().to_string())
        .collect();
    shown.join(", ")
}

/// `/model <id>` once the provider was asked for its models: changes the
/// model when the provider has `id`. When what it has could not be found
/// out, for the reason `listed` gives, the model is changed too and that is
/// said in place of success; an id it does not have would only fail at the
/// next message.
pub fn switch_model(
    engine: &mut Engine,
    id: &str,
    listed: Result<Vec<String>, String>,
) -> Vec<Shown> {
    // Gemini's ids are listed without the prefix and taken with it.
    let wanted = id.strip_prefix("models/").unwrap_or(id);
    let set = match &listed {
        Ok(models) if models.iter().any(|model| model == wanted) => {
            Status::success(format!("model set to {id} for this session"))
        }
        Ok(models) if !models.is_empty() => {
            return vec![Shown::Failure(
                ErrorBlock::new(format!("the provider has no model named {id}"))
                    .hint(models_hint(wanted, models)),
            )];
        }
        Ok(_) => Status::caution(format!(
            "model set to {id} for this session, unchecked: the provider lists no models"
        )),
        Err(reason) => Status::caution(format!(
            "model set to {id} for this session, unchecked: {reason}"
        )),
    };
    engine.set_model(id);
    vec![
        Shown::Status(set),
        Shown::Status(Status::info(format!(
            "`gpterminal config set model {id}` makes it the default"
        ))),
    ]
}

/// What is said once `/compact` replaced `replaced` messages by a summary.
pub fn compacted(replaced: usize) -> Status {
    Status::success(format!(
        "conversation compacted: {} summarised",
        units::counted(replaced, "message", "messages")
    ))
}

/// What is said when `/compact` was cancelled.
pub fn compaction_cancelled() -> Status {
    Status::info("cancelled; the conversation is as it was")
}

/// Why `/save` wrote nothing.
#[derive(Debug)]
pub enum Refused {
    /// Another conversation is saved under the name: what to show.
    Taken(ErrorBlock),
    Failed(SaveError),
}

/// Writes the session: under `name` when one is given, under its own name
/// otherwise, and under a dated one when it has none, as 3.x named a chat
/// saved with Ctrl+S. Returns the name it is saved under.
pub fn save(
    engine: &mut Engine,
    sessions: &SessionStore,
    clock: &Clock,
    name: Option<String>,
) -> Result<String, Refused> {
    let current = engine.session_name().map(str::to_owned);
    match name {
        Some(name) if current.as_deref() != Some(normalize_name(&name).as_str()) => {
            // Saving under the name of another conversation would replace
            // that one without a word. A name that is no session name is
            // refused before it is taken.
            let taken = sessions
                .exists(&name)
                .map_err(|error| Refused::Failed(error.into()))?;
            if taken {
                let taken = normalize_name(&name);
                return Err(Refused::Taken(
                    ErrorBlock::new(format!("a session named {taken} exists already")).hint(
                        format!(
                            "save under another name, or remove it first with \
                             `gpterminal sessions delete {taken}`"
                        ),
                    ),
                ));
            }
            engine.name_session(&name);
        }
        None if current.is_none() => {
            let dated = format!("{}-{}", engine.mode().as_str(), clock.local_now().compact());
            engine.name_session(&dated);
        }
        Some(_) | None => {}
    }
    engine.save(sessions).map_err(Refused::Failed)?;
    Ok(engine.session_name().unwrap_or_default().to_owned())
}

/// The commands, with their aliases, for `/help`.
pub fn help() -> Table {
    let mut table = Table::new(["command", "what it does"]);
    for entry in &CATALOG {
        let mut usage = entry.usage();
        for alias in entry.aliases {
            usage.push_str(&format!(", /{alias}"));
        }
        table.row([usage, entry.summary.to_owned()]);
    }
    table
}

/// The MCP servers and their tools, for `/mcp`.
pub fn mcp(servers: &[ServerStatus]) -> Shown {
    if servers.is_empty() {
        return Shown::Status(Status::info(
            "no MCP servers are set up; they go under `mcp_servers` in the config file",
        ));
    }
    let mut table = Table::new(["server", "state", "tools"]);
    for server in servers {
        let state = match &server.state {
            ServerState::Running => "running".to_owned(),
            ServerState::Down { reason } => match &server.log {
                Some(log) => format!("down: {reason} (log: {})", log.display()),
                None => format!("down: {reason}"),
            },
        };
        let tools = if server.tools.is_empty() {
            "none".to_owned()
        } else {
            server.tools.join(", ")
        };
        table.row([server.name.clone(), state, tools]);
    }
    Shown::Table(table)
}

fn tokens(engine: &Engine) -> KeyValues {
    let totals = engine.usage();
    let context = engine.context();
    let mut list = KeyValues::new();
    list.entry("model", engine.settings().model().to_owned());
    let mut input = format!("{} tokens", units::tokens(totals.usage.prompt_tokens()));
    if totals.usage.cached_input > 0 {
        input.push_str(&format!(
            ", {} of them read from the cache",
            units::tokens(totals.usage.cached_input)
        ));
    }
    list.entry("input", input);
    list.entry(
        "output",
        format!("{} tokens", units::tokens(totals.usage.output)),
    );
    let cost = match (totals.calls, totals.unpriced_calls) {
        (_, 0) => units::cost(totals.cost),
        (calls, unpriced) if calls == unpriced => "no price is known for this model".to_owned(),
        (_, unpriced) => format!(
            "{}, without {} no price is known for",
            units::cost(totals.cost),
            units::counted(unpriced as usize, "call", "calls")
        ),
    };
    list.entry("cost", cost);
    list.entry(
        "context",
        format!(
            "{} of {} tokens ({}%)",
            units::tokens(context.used),
            units::tokens(context.window),
            context.percent()
        ),
    );
    list.entry(
        "requests",
        units::counted(totals.calls as usize, "model call", "model calls"),
    );
    list
}

fn what_runs_unasked(mode: ApprovalMode) -> &'static str {
    match mode {
        ApprovalMode::Plan => "nothing is changed and nothing but inspection is run",
        ApprovalMode::Default => "file changes and commands are asked about",
        ApprovalMode::AutoEdit => "file changes are made unasked, commands are asked about",
        ApprovalMode::Yolo => {
            "nothing is asked about; what the command policy blocks still does not run"
        }
    }
}

/// What to say under the error for a model id the provider does not list:
/// the closest id it has, and what it has.
fn models_hint(wanted: &str, models: &[String]) -> String {
    let mut hint = String::new();
    if let Some(closest) = suggest::closest(models.iter().map(String::as_str), wanted) {
        hint.push_str(&format!("did you mean {closest}? "));
    }
    hint.push_str("the provider has: ");
    hint.push_str(
        &models
            .iter()
            .take(MODELS_NAMED)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", "),
    );
    if models.len() > MODELS_NAMED {
        hint.push_str(&format!(
            " and {} more (`gpterminal config models` lists them all)",
            models.len() - MODELS_NAMED
        ));
    }
    hint
}
