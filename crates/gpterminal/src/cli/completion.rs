use clap::Args;

use super::help::examples;
use super::init::ShellKind;

#[derive(Debug, Clone, Args)]
#[command(
    about = "Print a completion script for a shell",
    after_help = examples(&[
    "gpterminal completion bash > ~/.local/share/bash-completion/completions/gpterminal",
    "gpterminal completion zsh > \"${fpath[1]}/_gpterminal\"",
    "gpterminal completion fish > ~/.config/fish/completions/gpterminal.fish",
    "gpterminal completion powershell | Out-String | Invoke-Expression",
])
)]
pub struct CompletionArgs {
    /// Shell to generate the script for
    #[arg(value_enum)]
    pub shell: ShellKind,
}
