use clap::{Args, ValueEnum};

use super::help::examples;

#[derive(Debug, Clone, Args)]
#[command(
    about = "Print the shell integration: aliases, the Ctrl+G binding, the fix hook",
    long_about = "Print what a shell needs to work with GPTerminal: the aliases (gptchat, gptdo, vibe, \
                  fuck and the rest), the Ctrl+G binding that completes or corrects the command line, \
                  and a hook that hands the last command and its exit status to `fix`. \
                  Load it from the shell's startup file.",
    after_help = examples(&[
        "eval \"$(gpterminal init bash)\"                      # in ~/.bashrc",
        "eval \"$(gpterminal init zsh)\"                       # in ~/.zshrc",
        "gpterminal init fish | source                       # in ~/.config/fish/config.fish",
        "gpterminal init powershell | Out-String | Invoke-Expression   # in $PROFILE",
    ])
)]
pub struct InitArgs {
    /// Shell to print the integration for
    #[arg(value_enum)]
    pub shell: ShellKind,
}

/// The shells `init` and `completion` know.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ShellKind {
    Bash,
    Zsh,
    Fish,
    #[value(name = "powershell", alias = "pwsh")]
    PowerShell,
}
