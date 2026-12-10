use clap::Args;

use super::help::examples;

#[derive(Debug, Clone, Args)]
#[command(
    about = "Update GPTerminal to the latest release",
    long_about = "Download the latest release, verify it against the release's SHA256SUMS and replace \
                  this executable with it.",
    after_help = examples(&["gpterminal update", "gpterminal update --check", "gpterminal update --check --json"])
)]
pub struct UpdateArgs {
    /// Only report whether a newer release exists
    #[arg(long)]
    pub check: bool,

    /// With --check, print the result as JSON
    #[arg(long, requires = "check")]
    pub json: bool,
}
