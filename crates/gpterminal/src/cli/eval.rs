use std::path::PathBuf;

use clap::Args;

use super::help::examples;

#[derive(Debug, Clone, Args)]
#[command(
    about = "Run the command-safety policy against its regression suite",
    long_about = "Classify a fixture of commands with the local command-safety policy and compare each \
                  result with what is expected. No model is called and nothing is executed. Exits with \
                  status 1 when a case fails and 2 when the fixture cannot be used.",
    after_help = examples(&["gpterminal eval", "gpterminal eval --fixture cases.json --json"])
)]
pub struct EvalArgs {
    /// Print the report as JSON
    #[arg(long)]
    pub json: bool,

    /// JSON array of {name, command, expect} cases to run instead of the built-in suite
    #[arg(long, value_name = "PATH")]
    pub fixture: Option<PathBuf>,
}
