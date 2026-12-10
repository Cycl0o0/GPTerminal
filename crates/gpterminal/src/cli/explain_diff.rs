use std::path::PathBuf;

use clap::Args;

use super::help::examples;

#[derive(Debug, Clone, Args)]
#[command(
    about = "Explain the git diff in plain language",
    after_help = examples(&[
    "gpterminal explain-diff",
    "gpterminal explain-diff --staged src/",
    "git diff main...feature | gpterminal explain-diff",
])
)]
pub struct ExplainDiffArgs {
    /// Limit the diff to these paths
    #[arg(value_name = "PATH")]
    pub paths: Vec<PathBuf>,

    /// Explain what is staged instead of the working tree
    #[arg(long)]
    pub staged: bool,
}
