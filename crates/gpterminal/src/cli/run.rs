use clap::Args;

use super::help::examples;

#[derive(Debug, Clone, Args)]
#[command(
    about = "Plan one command for a request, review it and run it",
    long_about = "Plan one command for a request, show it with the safety policy's verdict, run it once \
                  you agree, and offer a corrected command if it fails. Exits with the status of the \
                  command that ran.",
    after_help = examples(&[
        "gpterminal run \"show the ten largest files under src\"",
        "gpterminal run --yes compress the logs directory",
    ])
)]
pub struct RunArgs {
    /// What the command should do
    #[arg(required = true, value_name = "REQUEST")]
    pub request: Vec<String>,

    /// Run without asking (never runs a denied command)
    #[arg(short, long)]
    pub yes: bool,
}

impl RunArgs {
    pub fn request(&self) -> String {
        super::joined(&self.request)
    }
}
