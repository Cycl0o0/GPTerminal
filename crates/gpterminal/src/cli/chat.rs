use clap::Args;
use gpterminal_core::settings::ApprovalMode;

use super::help::examples;

#[derive(Debug, Clone, Args)]
#[command(
    about = "Open a chat, or ask one question",
    long_about = "With a prompt or piped input, answer once and exit. Without either, open the \
                  conversation interface. The assistant can look at the working directory with its \
                  read-only tools; anything that changes files or runs commands follows the approval mode.",
    after_help = examples(&[
        "gpterminal chat",
        "gpterminal chat \"summarize this stack trace\"",
        "cat server.log | gpterminal chat \"what are the recurring failures?\"",
    ])
)]
pub struct ChatArgs {
    /// Question to answer once; omit it to open the conversation
    #[arg(value_name = "PROMPT")]
    pub prompt: Vec<String>,

    /// Keep the conversation under this name so it can be resumed
    #[arg(long, value_name = "NAME")]
    pub session: Option<String>,

    /// What tools may do without asking
    #[arg(long, value_name = "MODE", value_parser = super::approval_mode(), ignore_case = true)]
    pub approval: Option<ApprovalMode>,

    /// Answer yes where confirmation is asked (never runs a denied command)
    #[arg(short, long)]
    pub yes: bool,

    /// Converse in the terminal's scrollback instead of full screen
    #[arg(long)]
    pub inline: bool,
}

impl ChatArgs {
    pub fn prompt(&self) -> String {
        super::joined(&self.prompt)
    }
}
