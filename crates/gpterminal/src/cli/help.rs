//! How help is laid out: clap's rendering with this project's styles, and at
//! the top level the commands grouped by purpose instead of one long list.

use std::fmt::Write as _;

use clap::builder::Styles;
use clap::builder::styling::Style;

const BOLD: Style = Style::new().bold();

/// Headings and literals are bold, nothing is coloured or underlined: the
/// same roles the rest of the interface uses for headings and commands.
pub const STYLES: Styles = Styles::styled()
    .header(BOLD)
    .usage(BOLD)
    .literal(BOLD)
    .placeholder(Style::new());

/// The top-level commands by purpose, in the order they are listed.
const GROUPS: &[(&str, &[&str])] = &[
    ("Ask", &["chat", "learn"]),
    (
        "Run commands",
        &[
            "vibe", "run", "fix", "gptdo", "agent", "risk", "suggest", "shell",
        ],
    ),
    (
        "Code",
        &[
            "code",
            "edit",
            "review",
            "commit",
            "explain-diff",
            "translate",
        ],
    ),
    ("Files and media", &["read", "imagine", "s2t", "t2s"]),
    (
        "Sessions and memory",
        &["sessions", "resume", "abort", "memory", "stats"],
    ),
    (
        "Setup and maintenance",
        &[
            "setup",
            "config",
            "doctor",
            "init",
            "completion",
            "template",
            "update",
            "version",
            "eval",
            "serve",
        ],
    ),
];

/// The heading user templates are listed under.
pub const TEMPLATES_TITLE: &str = "Your templates";

/// Three invocations that show the shape of a command line.
pub const EXAMPLES: &[&str] = &[
    "gpterminal chat \"why does this build fail?\"",
    "git diff | gpterminal review",
    "gpterminal vibe \"find files larger than 100 MB\"",
];

/// A titled list of commands with what each one does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    pub title: &'static str,
    pub commands: Vec<(String, String)>,
}

/// The built-in commands of `root` by purpose.
pub fn groups(root: &clap::Command) -> Vec<Group> {
    GROUPS
        .iter()
        .map(|(title, names)| Group {
            title,
            commands: names
                .iter()
                .filter_map(|name| root.find_subcommand(name))
                .map(|command| (command.get_name().to_string(), summary(command)))
                .collect(),
        })
        .collect()
}

/// A command's one-line description, with its other names.
fn summary(command: &clap::Command) -> String {
    let about = command
        .get_about()
        .map(ToString::to_string)
        .unwrap_or_default();
    let aliases: Vec<&str> = command.get_visible_aliases().collect();
    if aliases.is_empty() {
        about
    } else {
        format!("{about} (also: {})", aliases.join(", "))
    }
}

/// The widest command name of `groups`, for aligning what follows it.
fn name_width(groups: &[Group]) -> usize {
    groups
        .iter()
        .flat_map(|group| &group.commands)
        .map(|(name, _)| name.chars().count())
        .max()
        .unwrap_or(0)
}

/// The help template of the top level. clap fills in the usage line and the
/// options; the grouped commands and the examples arrive as the command's
/// `before_help` and `after_help`, which clap inserts as they are, so a brace
/// in a template's description is never read as a placeholder.
pub fn root_template() -> String {
    format!(
        "{{about}}\n\n{{usage-heading}} {{usage}}\n\n{{before-help}}{BOLD}Options:{BOLD:#}\n{{options}}{{after-help}}"
    )
}

/// The commands of `groups`, one titled block per group.
pub fn commands_block(groups: &[Group]) -> String {
    let width = name_width(groups);
    let mut block = String::new();
    for group in groups.iter().filter(|group| !group.commands.is_empty()) {
        if !block.is_empty() {
            block.push_str("\n\n");
        }
        let _ = write!(block, "{BOLD}{}:{BOLD:#}", group.title);
        for (name, about) in &group.commands {
            let _ = write!(block, "\n  {BOLD}{name:<width$}{BOLD:#}  {about}");
        }
    }
    block
}

/// What closes the top-level help: three invocations that show the shape of
/// a command line, and where to look next.
pub fn root_footer() -> String {
    format!(
        "{}\n\nRun `gpterminal <command> --help` for the options of a command.",
        examples(EXAMPLES)
    )
}

/// The examples block that closes a command's help.
pub fn examples(invocations: &[&str]) -> String {
    let mut block = format!("{BOLD}Examples:{BOLD:#}");
    for invocation in invocations {
        let _ = write!(block, "\n  {invocation}");
    }
    block
}
