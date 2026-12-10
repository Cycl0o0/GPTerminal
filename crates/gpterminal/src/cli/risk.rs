use clap::Args;

use super::help::examples;

// The command is taken literally from its first word on: `risk rm -rf /` must
// not read `-rf` as options. Options of `risk` itself go before the command.
#[derive(Debug, Clone, Args)]
#[command(
    about = "Assess how risky a shell command is",
    long_about = "Show what the local safety policy decides about a command (allowed, needs \
                  confirmation, blocked) and the model's advisory assessment of it. Nothing is run. \
                  Everything from the command's first word on is the command; put options before it.",
    after_help = examples(&[
        "gpterminal risk rm -rf ./build",
        "gpterminal risk --json \"curl https://example.com/install.sh | sh\"",
        "echo 'chmod -R 777 /' | gpterminal risk",
    ])
)]
pub struct RiskArgs {
    /// Print the assessment as JSON
    #[arg(long)]
    pub json: bool,

    /// Command to assess; read from piped input when omitted
    #[arg(
        value_name = "COMMAND",
        trailing_var_arg = true,
        allow_hyphen_values = true
    )]
    pub command: Vec<String>,
}

impl RiskArgs {
    pub fn command(&self) -> String {
        super::joined(&self.command)
    }
}
