use clap::Args;

use super::help::examples;

#[derive(Debug, Clone, Args)]
#[command(
    about = "Show usage and cost",
    after_help = examples(&["gpterminal stats", "gpterminal stats --tui", "gpterminal stats --json"])
)]
pub struct StatsArgs {
    /// Open the full-screen dashboard
    #[arg(long, conflicts_with = "json")]
    pub tui: bool,

    /// Print the statistics as JSON
    #[arg(long)]
    pub json: bool,
}
