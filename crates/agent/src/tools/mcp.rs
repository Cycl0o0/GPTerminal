//! Calls to tools that MCP servers offer.
//!
//! A name that is not a built-in tool is looked up among the MCP tools. An
//! MCP tool changes things unless its server says otherwise, so it goes
//! through the approval matrix like a command: 3.x ran every one of them
//! unasked outside plan mode, read-only sessions included.

use serde_json::Value;

use super::{Call, Flow, Reply, Tools, capped};
use crate::approval::{Action, ApprovalRequest, McpRequest};
use crate::ports::McpFailure;

const PLAN_NOTICE: &str =
    "MCP tool not run: plan mode is read-only. It will run after the plan is approved.";

impl Tools {
    pub(super) async fn call_mcp(&self, name: &str, arguments: Value, call: &mut Call<'_>) -> Flow {
        let unknown = || Reply::error(format!("unknown tool {name}"));
        let mcp = self.mcp.as_ref().ok_or_else(unknown)?;
        let tool = mcp
            .tools()
            .into_iter()
            .find(|tool| tool.name == name)
            .ok_or_else(unknown)?;
        if !tool.read_only {
            self.require_writable(name)?;
        }
        self.permit(
            call,
            Action::Mcp {
                read_only: tool.read_only,
            },
            PLAN_NOTICE,
            "MCP tool call rejected by user.",
            || {
                ApprovalRequest::Mcp(McpRequest {
                    tool: tool.name.clone(),
                    server: tool.server.clone(),
                    arguments: arguments.clone(),
                })
            },
        )
        .await?;

        let server = &tool.server;
        let answer = call
            .unless_cancelled(mcp.call(name, arguments, call.cancel))
            .await?;
        match answer {
            Ok(text) if text.trim().is_empty() => Ok(Reply::ok("(no output)")),
            Ok(text) => Ok(Reply::ok(capped(text))),
            Err(McpFailure::Cancelled) => Err(Reply::cancelled()),
            Err(McpFailure::Tool(message)) => Err(Reply::error(format!(
                "mcp {server}: call: tool error: {message}"
            ))),
            Err(McpFailure::Transport(message)) => {
                Err(Reply::error(format!("mcp {server}: {message}")))
            }
            Err(McpFailure::TimedOut) => {
                Err(Reply::error(format!("mcp {server}: the call timed out")))
            }
        }
    }
}
