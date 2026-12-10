use clap::Args;

use super::help::examples;

#[derive(Debug, Clone, Args)]
#[command(
    about = "Delete a saved session so it can no longer be resumed",
    long_about = "Delete a saved chat, code, gptdo or agent session so it can no longer be resumed. \
                  Only GPTerminal's own saved state is removed; no command runs and no other file is touched.",
    after_help = examples(&["gpterminal abort refactor-logging", "gpterminal abort old-chat --yes"])
)]
pub struct AbortArgs {
    /// Session to delete
    pub session: String,

    /// Delete without asking
    #[arg(short, long)]
    pub yes: bool,
}
