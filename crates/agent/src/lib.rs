//! The conversation engine: the loop that runs a model turn, the tools the
//! model may call and what gates them, the MCP client and the web tools.
//!
//! Front ends drive a conversation and render its events. Nothing in this
//! crate prints or prompts; approvals go through the approver a front end
//! supplies.

pub mod approval;
pub mod compact;
pub mod engine;
pub mod events;
pub mod mcp;
pub mod ports;
pub mod project;
pub mod prompts;
pub mod runner;
pub mod slash;
pub mod snapshot;
pub mod toolbox;
pub mod tools;
pub mod web;
