use clap::{Args, Subcommand};

use super::help::examples;

#[derive(Debug, Clone, Args)]
#[command(
    about = "List and manage saved sessions",
    long_about = "Saved chat, code, gptdo and agent sessions. Without a subcommand, list them.",
    after_help = examples(&[
        "gpterminal sessions",
        "gpterminal sessions show refactor-logging --markdown",
        "gpterminal sessions rename old-name new-name",
        "gpterminal sessions delete scratch",
    ])
)]
pub struct SessionsArgs {
    /// Print the list as JSON
    #[arg(long)]
    pub json: bool,

    #[command(subcommand)]
    pub command: Option<SessionsCommand>,
}

#[derive(Debug, Clone, Subcommand)]
pub enum SessionsCommand {
    /// List saved sessions
    #[command(after_help = examples(&["gpterminal sessions list", "gpterminal sessions list --json"]))]
    List(ListArgs),
    /// Show one session
    #[command(after_help = examples(&[
        "gpterminal sessions show refactor-logging",
        "gpterminal sessions show refactor-logging --markdown > session.md",
    ]))]
    Show(ShowArgs),
    /// Give a session another name
    #[command(after_help = examples(&["gpterminal sessions rename old-name new-name"]))]
    Rename(RenameArgs),
    /// Delete a session
    #[command(
        visible_aliases = ["rm", "remove"],
        after_help = examples(&["gpterminal sessions delete scratch", "gpterminal sessions rm scratch --yes"])
    )]
    Delete(DeleteArgs),
}

#[derive(Debug, Clone, Args)]
pub struct ListArgs {
    /// Print the list as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Args)]
pub struct ShowArgs {
    /// Session to show
    pub session: String,

    /// Print the saved session as JSON (wins over --markdown, as in 3.3)
    #[arg(long)]
    pub json: bool,

    /// Print the conversation as Markdown
    #[arg(long)]
    pub markdown: bool,
}

#[derive(Debug, Clone, Args)]
pub struct RenameArgs {
    /// Current name
    pub old: String,

    /// New name
    pub new: String,
}

#[derive(Debug, Clone, Args)]
pub struct DeleteArgs {
    /// Session to delete
    pub session: String,

    /// Delete without asking
    #[arg(short, long, visible_alias = "force")]
    pub yes: bool,
}
