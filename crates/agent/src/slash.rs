//! The slash commands of a conversation: one catalog for every front end.
//!
//! A line whose first character is `/` is addressed to the program and not
//! to the model. This module names the commands, for `/help` and for
//! completion, and reads such a line into a [`Command`] or into the reason
//! it is none. Nothing is carried out here: a front end runs a command
//! against its engine and shows the outcome its own way.
//!
//! Only the first character decides, as in 3.x: a mistyped command is an
//! error and never a message to the model. A message that has to start with
//! a slash (a path, say) is typed with a space before it.

use gpterminal_core::settings::{ApprovalMode, Effort};
use gpterminal_core::suggest::closest;

#[cfg(test)]
mod tests;

/// What a line asks the program to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Help,
    /// Start the conversation afresh.
    Clear,
    /// Replace the conversation by a summary of it.
    Compact,
    /// Show the model, or with an id switch to it for this session.
    Model(Option<String>),
    /// Show the reasoning effort, or set it for this session.
    Effort(Option<Effort>),
    /// Show the approval mode, or change it.
    Approval(Option<ApprovalMode>),
    /// Show what the session has used and how full the context is.
    Tokens,
    /// Show the project's uncommitted changes.
    Diff,
    /// Show the state of the project's working tree.
    Status,
    /// Put back the files the assistant last wrote.
    Undo,
    /// Put a file before the model. The path is as typed, without the
    /// quotes it may have been wrapped in; whether it may be read is for
    /// the workspace to say.
    Add(String),
    /// Save the session, under the name given when there is one. The name
    /// is as typed; the session store says what it is stored under.
    Save(Option<String>),
    /// Copy the last answer to the clipboard.
    Copy,
    /// Show the MCP servers and their tools.
    Mcp,
    Quit,
}

/// A command as help and completion show it.
#[derive(Debug, Clone, Copy)]
pub struct Entry {
    /// Without the slash.
    pub name: &'static str,
    /// Other names the command answers to, kept from 3.x.
    pub aliases: &'static [&'static str],
    /// The argument as a usage line writes it: `<path>` for one that is
    /// required, `[id]` for one that may be left out, empty for none.
    pub argument: &'static str,
    /// What the command does, in one line.
    pub summary: &'static str,
    read: fn(&str) -> Result<Command, Refusal>,
}

impl Entry {
    /// The command as it is typed: `/add <path>`.
    pub fn usage(&self) -> String {
        if self.argument.is_empty() {
            format!("/{}", self.name)
        } else {
            format!("/{} {}", self.name, self.argument)
        }
    }
}

/// Every command, in the order help lists them.
pub static CATALOG: [Entry; 15] = [
    Entry {
        name: "help",
        aliases: &["h"],
        argument: "",
        summary: "List these commands",
        read: |argument| bare(argument, Command::Help),
    },
    Entry {
        name: "clear",
        aliases: &[],
        argument: "",
        summary: "Start the conversation afresh",
        read: |argument| bare(argument, Command::Clear),
    },
    Entry {
        name: "compact",
        aliases: &[],
        argument: "",
        summary: "Replace the conversation by a summary to free context",
        read: |argument| bare(argument, Command::Compact),
    },
    Entry {
        name: "model",
        aliases: &[],
        argument: "[id]",
        summary: "Show the model, or switch it for this session",
        read: |argument| match argument {
            "" => Ok(Command::Model(None)),
            id if id.contains(char::is_whitespace) => Err(Refusal::Takes("one model id".into())),
            id => Ok(Command::Model(Some(id.to_owned()))),
        },
    },
    Entry {
        name: "effort",
        aliases: &[],
        argument: "[level]",
        summary: "Show the reasoning effort, or set it for this session",
        read: |argument| choice(argument, Effort::parse, Effort::NAMES).map(Command::Effort),
    },
    Entry {
        name: "approval",
        aliases: &[],
        argument: "[mode]",
        summary: "Show the approval mode, or change it",
        read: |argument| {
            choice(argument, ApprovalMode::parse, ApprovalMode::NAMES).map(Command::Approval)
        },
    },
    Entry {
        name: "tokens",
        aliases: &[],
        argument: "",
        summary: "Show the tokens and cost of this session and how full the context is",
        read: |argument| bare(argument, Command::Tokens),
    },
    Entry {
        name: "diff",
        aliases: &[],
        argument: "",
        summary: "Show the uncommitted changes of the project",
        read: |argument| bare(argument, Command::Diff),
    },
    Entry {
        name: "status",
        aliases: &[],
        argument: "",
        summary: "Show the state of the project's working tree",
        read: |argument| bare(argument, Command::Status),
    },
    Entry {
        name: "undo",
        // 3.x's `/revert <path>` checked one file out of git; 4.0 keeps
        // snapshots of what the assistant wrote, so the name leads here.
        aliases: &["revert"],
        argument: "",
        summary: "Put back the files the assistant last wrote",
        read: |argument| bare(argument, Command::Undo),
    },
    Entry {
        name: "add",
        aliases: &[],
        argument: "<path>",
        summary: "Add a file to the conversation",
        read: |argument| match unquoted(argument) {
            "" => Err(Refusal::Missing),
            path => Ok(Command::Add(path.to_owned())),
        },
    },
    Entry {
        name: "save",
        aliases: &[],
        argument: "[name]",
        summary: "Save the session, under a name if one is given",
        read: |argument| {
            let name = Some(unquoted(argument)).filter(|name| !name.is_empty());
            Ok(Command::Save(name.map(str::to_owned)))
        },
    },
    Entry {
        name: "copy",
        aliases: &[],
        argument: "",
        summary: "Copy the last answer to the clipboard",
        read: |argument| bare(argument, Command::Copy),
    },
    Entry {
        name: "mcp",
        aliases: &[],
        argument: "",
        summary: "Show the MCP servers and their tools",
        read: |argument| bare(argument, Command::Mcp),
    },
    Entry {
        name: "quit",
        aliases: &["exit", "q"],
        argument: "",
        summary: "Leave the conversation",
        read: |argument| bare(argument, Command::Quit),
    },
];

/// Why a line that starts with a slash is not a command that can be run.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SlashError {
    /// No command has this name. `closest` is the name it resembles, when
    /// it resembles one.
    #[error("unknown command `/{name}`")]
    Unknown {
        name: String,
        closest: Option<&'static str>,
    },
    /// The command needs an argument and the line has none.
    #[error("`/{command}` needs an argument")]
    MissingArgument {
        command: &'static str,
        /// The command with its argument, as it is typed.
        usage: String,
    },
    /// The command does not take what the line gives it.
    #[error("`/{command}` does not take `{given}`")]
    InvalidArgument {
        command: &'static str,
        given: String,
        /// What it does take, in words that follow "takes": `no argument`,
        /// `one of: plan, default, auto-edit, yolo`.
        takes: String,
    },
}

impl SlashError {
    /// The one next step: the command that was probably meant, or how the
    /// command is typed.
    pub fn hint(&self) -> String {
        match self {
            SlashError::Unknown {
                closest: Some(name),
                ..
            } => format!("did you mean `/{name}`? `/help` lists the commands"),
            SlashError::Unknown { closest: None, .. } => {
                "`/help` lists the commands; a message that starts with a slash needs a space \
                 before it"
                    .to_owned()
            }
            SlashError::MissingArgument { usage, .. } => format!("usage: `{usage}`"),
            SlashError::InvalidArgument { command, takes, .. } => {
                format!("`/{command}` takes {takes}")
            }
        }
    }
}

/// Reads a line typed at the prompt of a conversation. `None` when the line
/// is for the model: its first character is not a slash, and it is not a
/// bare `exit`, which leaves as `/quit` does and as it did in 3.x.
pub fn parse(line: &str) -> Option<Result<Command, SlashError>> {
    if line.trim().eq_ignore_ascii_case("exit") {
        return Some(Ok(Command::Quit));
    }
    let line = line.strip_prefix('/')?;
    let (name, argument) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    Some(read(name, argument.trim()))
}

fn read(name: &str, argument: &str) -> Result<Command, SlashError> {
    // The command word was matched without regard to case in 3.x too.
    let wanted = name.to_ascii_lowercase();
    let answers_to = |entry: &&Entry| entry.name == wanted || entry.aliases.contains(&&*wanted);
    let Some(entry) = CATALOG.iter().find(answers_to) else {
        // A one-letter alias is one edit from every short slip, and is not
        // what anyone meant.
        let names = CATALOG
            .iter()
            .flat_map(|entry| std::iter::once(entry.name).chain(entry.aliases.iter().copied()))
            .filter(|name| name.len() > 1);
        return Err(SlashError::Unknown {
            name: name.to_owned(),
            closest: closest(names, &wanted),
        });
    };
    (entry.read)(argument).map_err(|refusal| match refusal {
        Refusal::Missing => SlashError::MissingArgument {
            command: entry.name,
            usage: entry.usage(),
        },
        Refusal::Takes(takes) => SlashError::InvalidArgument {
            command: entry.name,
            given: argument.to_owned(),
            takes,
        },
    })
}

/// What a command has against its argument, before the command is named.
enum Refusal {
    Missing,
    /// What the command takes in place of what it was given.
    Takes(String),
}

/// A command that takes no argument.
fn bare(argument: &str, command: Command) -> Result<Command, Refusal> {
    if argument.is_empty() {
        Ok(command)
    } else {
        Err(Refusal::Takes("no argument".to_owned()))
    }
}

/// An argument that is one of a setting's values, or left out.
fn choice<T>(
    argument: &str,
    parse: fn(&str) -> Option<T>,
    names: &[&str],
) -> Result<Option<T>, Refusal> {
    if argument.is_empty() {
        return Ok(None);
    }
    parse(&argument.to_ascii_lowercase())
        .map(Some)
        .ok_or_else(|| Refusal::Takes(format!("one of: {}", names.join(", "))))
}

/// `text` without the one pair of quotes around it: a path with a space in
/// it is often typed or pasted that way.
fn unquoted(text: &str) -> &str {
    ['"', '\'']
        .into_iter()
        .find_map(|quote| text.strip_prefix(quote)?.strip_suffix(quote))
        .unwrap_or(text)
}
