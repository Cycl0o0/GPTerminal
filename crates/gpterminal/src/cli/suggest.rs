use clap::Args;

use super::help::examples;

/// The name of the command, for the one place that must know it before clap
/// runs (see [`crate::cli::literal`]).
pub const NAME: &str = "suggest";

// Shell key bindings pass the edit buffer as the argument and put whatever is
// printed back into it. The buffer is therefore never read as options: not
// `--help`, not a global option. `literal::protect` sees to that before clap
// parses the line; `disable_help_flag` keeps `-h` out of the usage line.
#[derive(Debug, Clone, Args)]
#[command(
    about = "Complete or correct a command line (used by the Ctrl+G binding)",
    disable_help_flag = true,
    long_about = "Print a completed or corrected version of a command line, and nothing else: the \
                  Ctrl+G binding of `gpterminal init` replaces the edit buffer with it. Everything \
                  after `suggest` is the buffer, dashes included.",
    after_help = examples(&["gpterminal suggest \"git comit -m fix\"", "gpterminal suggest tar extract archive.tgz"])
)]
pub struct SuggestArgs {
    /// The command line as typed so far
    #[arg(
        value_name = "BUFFER",
        trailing_var_arg = true,
        allow_hyphen_values = true
    )]
    pub buffer: Vec<String>,
}

impl SuggestArgs {
    pub fn buffer(&self) -> String {
        super::joined(&self.buffer)
    }
}
