use std::path::PathBuf;

use clap::Args;

use super::help::examples;

#[derive(Debug, Clone, Args)]
#[command(
    about = "Change a file as instructed, after showing the diff",
    after_help = examples(&[
    "gpterminal edit src/config.rs \"read the port from the PORT variable\"",
    "gpterminal edit README.md fix the typos",
])
)]
pub struct EditArgs {
    /// File to change
    pub file: PathBuf,

    /// What to change
    #[arg(required = true, value_name = "INSTRUCTION")]
    pub instruction: Vec<String>,

    /// Write the change without asking
    #[arg(short, long)]
    pub yes: bool,
}

impl EditArgs {
    pub fn instruction(&self) -> String {
        super::joined(&self.instruction)
    }
}
