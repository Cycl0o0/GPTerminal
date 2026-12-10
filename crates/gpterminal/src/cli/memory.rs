use clap::{Args, Subcommand};

use super::help::examples;

#[derive(Debug, Clone, Args)]
#[command(
    about = "Manage what the assistant remembers between conversations",
    long_about = "Facts the assistant keeps between conversations. Without a subcommand, list them.",
    after_help = examples(&[
        "gpterminal memory set editor I use neovim with the default keymap",
        "gpterminal memory search neovim",
        "gpterminal memory delete editor",
    ])
)]
pub struct MemoryArgs {
    #[command(subcommand)]
    pub command: Option<MemoryCommand>,
}

#[derive(Debug, Clone, Subcommand)]
pub enum MemoryCommand {
    /// List everything remembered
    #[command(after_help = examples(&["gpterminal memory list"]))]
    List,
    /// Remember a fact under a key
    #[command(after_help = examples(&[
        "gpterminal memory set editor I use neovim with the default keymap",
    ]))]
    Set(SetArgs),
    /// Forget one key
    #[command(after_help = examples(&["gpterminal memory delete editor"]))]
    Delete(DeleteArgs),
    /// Forget everything
    #[command(after_help = examples(&["gpterminal memory clear", "gpterminal memory clear --yes"]))]
    Clear(ClearArgs),
    /// Find memories that mention a text
    #[command(after_help = examples(&["gpterminal memory search neovim"]))]
    Search(SearchArgs),
}

#[derive(Debug, Clone, Args)]
pub struct SetArgs {
    /// Short name of the fact
    pub key: String,

    /// What to remember
    #[arg(required = true, value_name = "VALUE")]
    pub value: Vec<String>,
}

impl SetArgs {
    pub fn value(&self) -> String {
        super::joined(&self.value)
    }
}

#[derive(Debug, Clone, Args)]
pub struct DeleteArgs {
    /// Key to forget
    pub key: String,
}

#[derive(Debug, Clone, Args)]
pub struct ClearArgs {
    /// Forget without asking
    #[arg(short, long)]
    pub yes: bool,
}

#[derive(Debug, Clone, Args)]
pub struct SearchArgs {
    /// Text to look for in keys and values
    #[arg(required = true, value_name = "QUERY")]
    pub query: Vec<String>,
}

impl SearchArgs {
    pub fn query(&self) -> String {
        super::joined(&self.query)
    }
}
