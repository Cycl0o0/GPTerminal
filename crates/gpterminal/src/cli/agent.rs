use clap::Args;
use gpterminal_core::settings::ApprovalMode;

use super::help::examples;

#[derive(Debug, Clone, Args)]
#[command(
    about = "Work on an objective with tools until it is done",
    long_about = "Give the assistant an objective and let it work with its tools (read, search, run \
                  commands, edit files) until it is done or out of steps. The approval mode decides \
                  what it may do without asking; a command the safety policy denies never runs.",
    after_help = examples(&[
        "gpterminal agent \"add a --json flag to the export command and test it\"",
        "gpterminal agent --plan --session migrate \"move the config loader to serde\"",
    ])
)]
pub struct AgentArgs {
    /// What to get done
    #[arg(required = true, value_name = "OBJECTIVE")]
    pub objective: Vec<String>,

    /// Save progress under this name so the run can be resumed
    #[arg(long, value_name = "NAME")]
    pub session: Option<String>,

    /// Most model calls the run may make
    #[arg(
        long,
        value_name = "N",
        default_value_t = 50,
        value_parser = super::at_least_one,
        allow_negative_numbers = true
    )]
    pub max_steps: u32,

    /// Write a plan and ask for approval before doing anything
    #[arg(long)]
    pub plan: bool,

    /// Answer yes where confirmation is asked (never runs a denied command)
    #[arg(short, long)]
    pub yes: bool,

    /// What tools may do without asking
    #[arg(long, value_name = "MODE", value_parser = super::approval_mode(), ignore_case = true)]
    pub approval: Option<ApprovalMode>,
}

impl AgentArgs {
    pub fn objective(&self) -> String {
        super::joined(&self.objective)
    }
}
