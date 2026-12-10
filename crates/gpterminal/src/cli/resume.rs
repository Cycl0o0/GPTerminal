use clap::Args;

use super::help::examples;

#[derive(Debug, Clone, Args)]
#[command(
    about = "Continue a saved session, or export it",
    after_help = examples(&[
    "gpterminal resume                 # pick from a list",
    "gpterminal resume refactor-logging",
    "gpterminal resume refactor-logging --export > session.json",
])
)]
pub struct ResumeArgs {
    /// Session to continue; on a terminal, omit it to pick from a list
    pub session: Option<String>,

    /// Print the saved session as JSON instead of continuing it
    #[arg(long, requires = "session")]
    pub export: bool,
}
