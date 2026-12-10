use clap::Args;

use super::help::examples;

#[derive(Debug, Clone, Args)]
#[command(
    about = "Repair the last command that failed",
    long_about = "Propose a repaired version of the last command that failed. The command and its exit \
                  status come from the shell integration (`gpterminal init`), or from the shell's \
                  history file when the integration is not loaded. The failed command is not run again \
                  unless you agree or pass --rerun.",
    after_help = examples(&["gpterminal fix", "fuck          # the alias `gpterminal init` defines"])
)]
pub struct FixArgs {
    /// Run the repaired command without asking (never runs a denied command)
    #[arg(short, long)]
    pub yes: bool,

    /// Run the failed command again to capture its error output
    #[arg(long)]
    pub rerun: bool,

    /// Accepted and ignored: the 3.x PowerShell integration passes its own
    /// arguments (`$args`) on to `fix`.
    #[arg(hide = true, trailing_var_arg = true, allow_hyphen_values = true)]
    pub ignored: Vec<String>,
}
