use clap::Args;

use super::help::examples;

#[derive(Debug, Clone, Args)]
#[command(
    about = "Turn a description into one shell command",
    long_about = "Turn a description into one shell command, show it with the safety policy's verdict \
                  and run it once you agree. When standard output is not a terminal, only the command \
                  is printed. Piped input is added to the description as context.",
    after_help = examples(&[
        "gpterminal vibe \"find files larger than 100 MB\"",
        "gpterminal vibe --yes show my public IP address",
        "cmd=$(gpterminal vibe \"count lines of Rust code\")",
    ])
)]
pub struct VibeArgs {
    /// What the command should do; read from piped input when omitted
    #[arg(value_name = "DESCRIPTION")]
    pub description: Vec<String>,

    /// Run without asking (never runs a denied command)
    #[arg(short, long)]
    pub yes: bool,
}

impl VibeArgs {
    pub fn description(&self) -> String {
        super::joined(&self.description)
    }
}
