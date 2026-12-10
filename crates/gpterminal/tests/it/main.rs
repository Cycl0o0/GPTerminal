//! The built binary, run the way a user or a script runs it: against a
//! state directory of its own, with no credential and no terminal.

mod completion;
mod config;
mod conversations;
mod init;
mod learn;
mod media;
mod ops;
mod run_commands;
mod serve;
// The shell's tests use Unix programs and a pseudo-terminal; on Windows the
// shell is a preview.
#[cfg(unix)]
mod shell;
mod signals;
mod support;
mod templates;
mod text;
mod top_level;
