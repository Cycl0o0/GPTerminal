use clap::Args;
use gpterminal_core::settings::{ApprovalMode, Effort};

use super::help::examples;

// The model of a code session is chosen with the global `--model`, which 3.3
// spelled the same way on this command. (A doc comment here would become the
// command's help text.)
#[derive(Debug, Clone, Args)]
#[command(
    about = "Work on a codebase in an interactive session",
    long_about = "Open a coding session in the current project: the assistant reads and searches the \
                  code, proposes edits as diffs and runs commands, within the approval mode.",
    after_help = examples(&[
        "gpterminal code",
        "gpterminal code --session myproject",
        "gpterminal code --model claude-sonnet-5-5 --approval auto-edit --effort high",
    ])
)]
pub struct CodeArgs {
    /// Keep the session under this name so it can be resumed
    #[arg(long, value_name = "NAME")]
    pub session: Option<String>,

    /// What tools may do without asking
    #[arg(long, value_name = "MODE", value_parser = super::approval_mode(), ignore_case = true)]
    pub approval: Option<ApprovalMode>,

    /// Reasoning effort for this session
    #[arg(long, value_name = "LEVEL", value_parser = super::effort(), ignore_case = true)]
    pub effort: Option<Effort>,

    /// Work in the terminal's scrollback instead of full screen
    #[arg(long, visible_alias = "no-tui")]
    pub inline: bool,
}
