use clap::Args;

use super::help::examples;

#[derive(Debug, Clone, Args)]
#[command(
    about = "Carry out a request as a sequence of approved commands",
    after_help = examples(&[
    "gpterminal gptdo \"set up a Python virtualenv and install requests\"",
    "gpterminal gptdo --session cleanup --yes remove the build directories",
    "gpterminal gptdo --json \"list the five largest files\" > report.json",
])
)]
pub struct GptdoArgs {
    /// What to get done
    #[arg(required = true, value_name = "REQUEST")]
    pub request: Vec<String>,

    /// Save progress under this name so the run can be resumed
    #[arg(long, value_name = "NAME")]
    pub session: Option<String>,

    /// Answer yes where confirmation is asked (never runs a denied command)
    #[arg(short, long)]
    pub yes: bool,

    /// Print one JSON report of the run on standard output; ask nothing
    #[arg(long)]
    pub json: bool,
}

impl GptdoArgs {
    pub fn request(&self) -> String {
        super::joined(&self.request)
    }
}
