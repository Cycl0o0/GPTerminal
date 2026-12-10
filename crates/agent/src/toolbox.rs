//! What the conversation runner needs from the tool layer.
//!
//! The runner knows nothing about individual tools. It offers the model the
//! definitions it is given, hands every call back, and stores the outcome.

use std::time::Duration;

use async_trait::async_trait;
use gpterminal_ai::{ToolCall, ToolDef};
use gpterminal_core::settings::ApprovalMode;
use tokio_util::sync::CancellationToken;

use crate::snapshot::Undo;

/// The built-in tool names, in the order they are offered. They are part of
/// the saved-session format, and MCP tools may not take any of them.
pub const BUILTIN_TOOLS: [&str; 12] = [
    "read_file",
    "list_directory",
    "search_text",
    "glob",
    "web_search",
    "fetch_url",
    "save_memory",
    "delete_memory",
    "run_command",
    "execute_code",
    "write_file",
    "edit_file",
];

/// How a tool call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    Ok,
    /// The tool ran and failed, or its arguments were unusable.
    Error,
    /// The policy, the approval mode or the user refused it.
    Denied,
    Cancelled,
}

/// The result of one tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutcome {
    pub status: ToolStatus,
    /// What the model reads. A failure starts with `Error: `, which 3.x
    /// clients of the serve protocol test for.
    pub text: String,
    pub duration: Duration,
    /// Exit status of the process the tool ran, when it ran one.
    pub exit_code: Option<i32>,
}

/// Receives what a tool produces while it is still running.
pub trait ToolProgress: Send + Sync {
    /// A piece of the call's live output, such as command output as it arrives.
    fn output(&self, call_id: &str, chunk: &str);

    /// Something the user should see about the call that is not its result:
    /// a failed hook, an MCP server that had to be restarted.
    fn notice(&self, call_id: &str, text: &str);
}

/// The tool layer as the runner sees it.
#[async_trait]
pub trait Toolbox: Send + Sync {
    /// The tools to offer the model under `mode`, in a stable order. A tool
    /// that cannot run in that mode is not listed.
    fn definitions(&self, mode: ApprovalMode) -> Vec<ToolDef>;

    /// Runs one call under `mode`. It never fails: a refusal, a bad argument
    /// and a crash are all outcomes the model can read.
    async fn call(
        &self,
        call: &ToolCall,
        mode: ApprovalMode,
        progress: &dyn ToolProgress,
        cancel: &CancellationToken,
    ) -> ToolOutcome;

    /// Marks the start of a user turn. File snapshots taken from here on
    /// belong to that turn.
    fn begin_turn(&self);

    /// Puts back the files written during the latest turn that wrote any,
    /// unless one of them changed since it was written.
    fn undo_last_turn(&self) -> std::io::Result<Undo>;
}
