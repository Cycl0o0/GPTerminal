use clap::Args;

use super::help::examples;

#[derive(Debug, Clone, Args)]
#[command(
    about = "Check the configuration and the safety switches",
    long_about = "Check that GPTerminal can work as configured: the provider and its credential, the \
                  model, the config file, the endpoints in use, the command-safety and redaction \
                  switches, MCP servers, shell integration. Exits with status 1 when a required check \
                  fails; warnings do not change the status.",
    after_help = examples(&["gpterminal doctor", "gpterminal doctor --online", "gpterminal doctor --json"])
)]
pub struct DoctorArgs {
    /// Print the report as JSON
    #[arg(long)]
    pub json: bool,

    /// Also verify the credential with one model-list request
    #[arg(long)]
    pub online: bool,
}
