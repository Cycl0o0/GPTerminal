use std::path::PathBuf;

use clap::Args;

use super::help::examples;

#[derive(Debug, Clone, Args)]
#[command(
    about = "Review a file or the git diff for bugs, risks and missing tests",
    long_about = "Review a file, the git diff of the working tree, the staged diff, or a diff piped in. \
                  Review only reads: it writes no file, changes nothing in git and runs no command.",
    after_help = examples(&[
        "gpterminal review",
        "gpterminal review --staged",
        "gpterminal review src/parser.rs",
        "git diff main...feature | gpterminal review",
    ])
)]
pub struct ReviewArgs {
    /// File to review instead of a diff
    pub file: Option<PathBuf>,

    /// Review what is staged instead of the working tree
    #[arg(long)]
    pub staged: bool,
}
