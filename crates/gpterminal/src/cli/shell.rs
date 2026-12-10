use std::ffi::OsString;

use clap::{Args, Subcommand};

use super::help::examples;

// A word after the options is a script, or after `-c` the name the command
// string runs under, so `install`, `uninstall` and `status` are subcommands
// only as the first word: `args_conflicts_with_subcommands` stops clap from
// looking for them once an option or a script has been seen.
#[derive(Debug, Clone, Args)]
#[command(
    about = "Start the GPTerminal shell",
    args_conflicts_with_subcommands = true,
    long_about = "Start gptsh, a bash-compatible shell with AI at the prompt: `? question` asks the \
                  model, `# request` proposes a command to edit and run, Ctrl+G completes the line, \
                  and a failed command can be repaired with `fix`. With -c, a script or piped input \
                  it runs like any other shell and prints nothing of its own.",
    after_help = examples(&[
        "gpterminal shell",
        "gpterminal shell -c 'echo \"$0: $1\"' name arg",
        "gpterminal shell ./deploy.sh staging",
        "gpterminal shell install       # make it the login shell",
    ])
)]
pub struct ShellArgs {
    #[command(subcommand)]
    pub action: Option<ShellAction>,

    /// Run a command string and exit with its status
    #[arg(short = 'c', value_name = "STRING")]
    pub command: Option<String>,

    /// Act as a login shell: read the profile files first
    #[arg(short, long)]
    pub login: bool,

    /// Do not read the rc file
    #[arg(long)]
    pub norc: bool,

    /// Do not read the profile files
    #[arg(long)]
    pub noprofile: bool,

    /// Script to run and its arguments; after -c, the name and arguments of the command string
    #[arg(
        value_name = "ARGS",
        trailing_var_arg = true,
        allow_hyphen_values = true
    )]
    pub args: Vec<OsString>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Subcommand)]
pub enum ShellAction {
    /// Make gptsh the login shell, after showing every step
    #[command(after_help = examples(&["gpterminal shell install"]))]
    Install,
    /// Restore the previous login shell
    #[command(after_help = examples(&["gpterminal shell uninstall"]))]
    Uninstall,
    /// Report the login shell, the gptsh link and the startup files in use
    #[command(after_help = examples(&["gpterminal shell status"]))]
    Status,
}
