//! The full-screen interfaces: the conversation UI that chat and code share,
//! and the usage dashboard; and what the slash commands of a conversation
//! do, which the command crate's inline REPL shares with the full-screen UI.

pub mod calls;
pub mod conversation;
pub mod screen;
pub mod slash;
pub mod stats;
