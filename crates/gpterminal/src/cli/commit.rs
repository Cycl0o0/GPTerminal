use clap::Args;

use super::help::examples;

#[derive(Debug, Clone, Args)]
#[command(
    about = "Write a commit message for the staged changes",
    after_help = examples(&[
    "gpterminal commit",
    "gpterminal commit --conventional --apply",
    "git commit -m \"$(gpterminal commit)\"",
])
)]
pub struct CommitArgs {
    /// Write a Conventional Commits subject
    #[arg(long)]
    pub conventional: bool,

    /// Create the commit with the generated message, after asking
    #[arg(long)]
    pub apply: bool,

    /// With --apply, commit without asking
    #[arg(short, long, requires = "apply")]
    pub yes: bool,
}
