//! The `gpterminal` program: the command line, what every command is handed,
//! and the commands themselves.
//!
//! [`app::run`] takes the arguments to an exit status. `cli` holds the clap
//! types, one file per command; `commands` the matching `run` functions;
//! [`context::Ctx`] is what a command receives, and [`conversation`] builds
//! what the conversational ones run their engine on. Failures of any kind
//! end in [`report`], the one place that prints an error.

pub mod app;
pub mod cli;
pub mod commands;
pub mod context;
pub mod conversation;
pub mod inline;
pub mod interrupt;
pub(crate) mod json;
pub(crate) mod line_editor;
pub mod overview;
pub(crate) mod repl;
pub mod report;
pub mod templates;
pub mod usage_error;
