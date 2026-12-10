//! The system prompts of the conversational modes, and the few fixed
//! messages the agent sends, next to the code that reads what comes back.
//!
//! A prompt is built from what is true for this conversation: the machine,
//! the interpreter that will run commands, the tools that are offered and
//! what the approval mode does with them. A prompt that named a tool the
//! model does not have, or promised an approval that will not be asked for,
//! would be answered by calls that fail.

use std::fmt::Write as _;

use gpterminal_ai::ToolDef;
use gpterminal_core::integration::{ALIASES, BINARY};
use gpterminal_core::session::{PlanStatus, PlanStep};
use gpterminal_core::settings::ApprovalMode;
use gpterminal_core::system::SystemInfo;
use gpterminal_exec::{Dialect, Interpreter};

use crate::toolbox::BUILTIN_TOOLS;

#[cfg(test)]
mod tests;

/// What a system prompt is built from.
#[derive(Debug, Clone, Copy)]
pub struct Facts<'a> {
    pub system: &'a SystemInfo,
    /// The interpreter that runs the model's command lines.
    pub interpreter: &'a Interpreter,
    /// The tools offered in this conversation; empty when there are none.
    pub tools: &'a [ToolDef],
    pub approval: ApprovalMode,
    /// The memory block (`Memory::prompt_block`), or empty.
    pub memory: &'a str,
    /// The project context (`ProjectContext::to_prompt`), or empty.
    pub project: &'a str,
}

impl Facts<'_> {
    fn has(&self, tool: &str) -> bool {
        self.tools.iter().any(|offered| offered.name == tool)
    }

    fn has_any(&self, tools: &[&str]) -> bool {
        tools.iter().any(|tool| self.has(tool))
    }

    /// The offered tools that are not built in: those of MCP servers.
    fn server_tools(&self) -> Vec<&str> {
        self.tools
            .iter()
            .map(|tool| tool.name.as_str())
            .filter(|name| !BUILTIN_TOOLS.contains(name))
            .collect()
    }
}

/// What the model is told about each built-in tool, grouped by what the
/// tools are for. A tool is mentioned only when it is offered.
const TOOL_GROUPS: &[(&str, &[(&str, &str)])] = &[
    (
        "Explore",
        &[
            (
                "read_file",
                "read_file (offset and limit page through a large file)",
            ),
            ("list_directory", "list_directory"),
            ("glob", "glob (find files by name pattern)"),
            (
                "search_text",
                "search_text (search file contents with a regular expression)",
            ),
        ],
    ),
    (
        "Run",
        &[
            ("run_command", "run_command (one command line)"),
            (
                "execute_code",
                "execute_code (a short program in a language you name)",
            ),
        ],
    ),
    (
        "Change",
        &[
            (
                "write_file",
                "write_file (a new file, or a whole file rewritten)",
            ),
            (
                "edit_file",
                "edit_file (replace exact text in an existing file; prefer it for a targeted change)",
            ),
        ],
    ),
    (
        "Web",
        &[("web_search", "web_search"), ("fetch_url", "fetch_url")],
    ),
    (
        "Memory",
        &[
            (
                "save_memory",
                "save_memory (keep a fact about the user or the project for later sessions)",
            ),
            ("delete_memory", "delete_memory"),
        ],
    ),
];

const WRITE_TOOLS: [&str; 2] = ["write_file", "edit_file"];

/// The tools section, or nothing when no tool is offered.
fn tools_section(facts: &Facts<'_>) -> String {
    if facts.tools.is_empty() {
        return String::new();
    }
    let mut section = String::from("Tools you can call:");
    for (group, notes) in TOOL_GROUPS {
        let offered: Vec<&str> = notes
            .iter()
            .filter(|(tool, _)| facts.has(tool))
            .map(|(_, note)| *note)
            .collect();
        if !offered.is_empty() {
            let _ = write!(section, "\n- {group}: {}.", offered.join(", "));
        }
    }
    let other = facts.server_tools();
    if !other.is_empty() {
        let _ = write!(
            section,
            "\n- From connected servers: {}. Their descriptions say what they do.",
            other.join(", ")
        );
    }
    if facts.has("run_command") {
        let shell = facts.interpreter.name();
        let syntax = match facts.interpreter.dialect() {
            Dialect::Posix => "Write POSIX shell syntax; pipes, redirections and globs work.",
            Dialect::PowerShell => "Write PowerShell syntax, not bash.",
            Dialect::Cmd => "Write cmd.exe syntax, not bash or PowerShell.",
        };
        let _ = write!(
            section,
            "\nrun_command hands its line to {shell} in the working directory. {syntax}"
        );
    }
    section
}

/// What the approval mode does with the tools that are offered. The model
/// is told what will happen, not what a mode is called elsewhere.
fn approval_section(facts: &Facts<'_>) -> String {
    if facts.tools.is_empty() {
        return String::new();
    }
    let commands = facts.has("run_command");
    let writes = facts.has_any(&WRITE_TOOLS);
    let code = facts.has("execute_code");
    let memory = facts.has_any(&["save_memory", "delete_memory"]);
    let mut lines = Vec::new();
    match facts.approval {
        ApprovalMode::Plan => {
            lines.push(
                "This session is in plan mode: nothing you do here changes anything. Reading, \
                 searching and commands that only inspect state work; whatever would change \
                 files or state is refused or not offered. Work out what should be done and \
                 present it as a plan."
                    .to_owned(),
            );
        }
        ApprovalMode::Default | ApprovalMode::AutoEdit => {
            if commands {
                lines.push(
                    "Commands that only inspect state run at once. Any other command is shown \
                     to the user and runs only if they approve it."
                        .to_owned(),
                );
            }
            if writes {
                lines.push(match facts.approval {
                    ApprovalMode::AutoEdit => {
                        "File writes and edits are applied without asking, except to sensitive \
                         paths (.git, .env files, shell startup files), which wait for the \
                         user's approval."
                    }
                    _ => {
                        "File writes and edits are shown to the user as a diff and applied only \
                         if they approve."
                    }
                }
                .to_owned());
            }
            if code {
                lines.push(
                    "execute_code shows the program to the user and runs it only if they \
                     approve."
                        .to_owned(),
                );
            }
            if memory {
                lines.push(
                    match facts.approval {
                        ApprovalMode::AutoEdit => "Memory changes are applied without asking.",
                        _ => "Saving or deleting a memory waits for the user's approval.",
                    }
                    .to_owned(),
                );
            }
            if !facts.server_tools().is_empty() {
                lines.push(
                    "A tool of a connected server waits for the user's approval unless its \
                     server marks it as read-only."
                        .to_owned(),
                );
            }
            if !lines.is_empty() {
                lines.push(
                    "Do not ask in text for permission the approval prompt already covers: \
                     make the call."
                        .to_owned(),
                );
            }
        }
        ApprovalMode::Yolo => {
            lines.push(
                "Commands, programs, file changes and every other tool run without asking the \
                 user. Nobody reviews an action before it happens, so check before you act."
                    .to_owned(),
            );
        }
    }
    if commands {
        lines.push(
            "A local safety policy refuses destructive commands in every mode. A refusal, by \
             the policy or by the user, comes back as the result of the call: do not send the \
             same call again."
                .to_owned(),
        );
    }
    if lines.is_empty() {
        return String::new();
    }
    format!(
        "What happens when you call a tool:\n- {}",
        lines.join("\n- ")
    )
}

/// The commands without a shell alias that users ask about.
const PLAIN_COMMANDS: &[(&str, &str)] = &[
    (
        "init <shell>",
        "print the shell integration: aliases and key bindings",
    ),
    ("memory", "manage the facts kept across sessions"),
    ("config", "show and change settings"),
    ("setup", "choose a provider, a model and a credential"),
    ("doctor", "check the installation and the configuration"),
];

/// What each aliased command is for, by subcommand.
const COMMAND_PURPOSES: &[(&str, &str)] = &[
    ("fix", "correct the last failed shell command"),
    ("chat", "chat with an assistant that can use tools"),
    (
        "gptdo",
        "carry out a multi-step task as a series of commands",
    ),
    ("run", "generate one command from a description and run it"),
    (
        "edit",
        "edit a file from an instruction, with a diff to approve",
    ),
    ("review", "review a file or a git diff"),
    ("commit", "write a commit message for the staged changes"),
    ("resume", "continue a saved session"),
    ("explain-diff", "explain a git diff"),
    ("sessions", "list and manage saved sessions"),
    ("s2t", "transcribe speech to text"),
    ("t2s", "speak text aloud"),
    ("risk", "assess how risky a shell command is"),
    ("vibe", "turn a description into one shell command"),
    (
        "read",
        "answer questions about a file, source code or an image",
    ),
    ("imagine", "generate an image from a description"),
    ("stats", "show usage and cost"),
    ("agent", "pursue an objective autonomously"),
    (
        "suggest",
        "complete or correct the command line being typed",
    ),
    ("code", "coding assistant that works in the current project"),
    (
        "translate",
        "translate source code to another programming language",
    ),
    (
        "shell",
        "gptsh, a bash-compatible shell with AI at the prompt",
    ),
    ("learn", "a hands-on lesson on a command or a task"),
];

/// The program's own commands, so that the assistant can answer questions
/// about them. Aliases come from the table the shell integration installs.
fn command_catalogue() -> String {
    let mut catalogue = String::from("GPTerminal commands (the user may ask about them):");
    for alias in &ALIASES {
        let purpose = COMMAND_PURPOSES
            .iter()
            .find(|(subcommand, _)| *subcommand == alias.subcommand)
            .map_or("", |(_, purpose)| *purpose);
        let _ = write!(
            catalogue,
            "\n- {BINARY} {} (alias: {}): {purpose}",
            alias.subcommand, alias.name
        );
    }
    for (command, purpose) in PLAIN_COMMANDS {
        let _ = write!(catalogue, "\n- {BINARY} {command}: {purpose}");
    }
    catalogue
}

/// Joins the parts of a prompt with blank lines, leaving out empty ones.
fn assemble(parts: &[&str]) -> String {
    parts
        .iter()
        .map(|part| part.trim())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// The system prompt of `gpterminal chat`.
pub fn chat(facts: &Facts<'_>) -> String {
    let opening = format!(
        "You are GPTerminal, an AI assistant running in a terminal on {}.\n\
         You help with shell commands, system administration, programming and general \
         questions, and you fit your advice to the system described below.",
        facts.system.os
    );
    let mut manner = String::new();
    if !facts.tools.is_empty() {
        manner.push_str(
            "Use your tools when looking is better than guessing: read the file, run the \
             command, check the page.\n",
        );
    }
    manner.push_str(
        "Use markdown when it helps.\n\
         Respond in the language matching the user's locale from the system context.",
    );
    assemble(&[
        &opening,
        &tools_section(facts),
        &approval_section(facts),
        &manner,
        &command_catalogue(),
        facts.memory,
        &facts.system.context_block(),
    ])
}

/// The system prompt of `gpterminal code`.
pub fn code(facts: &Facts<'_>) -> String {
    let opening = format!(
        "You are GPTCode, an expert coding agent running in a terminal on {}. You work \
         directly in the user's repository: you read, search, run, edit and verify yourself, \
         and you hand work back only when a step truly needs the user.",
        facts.system.os
    );
    let method = if facts.has_any(&WRITE_TOOLS) {
        "How to work:\n\
         1. Investigate before acting. Find the relevant code by name and by content, then \
         read the exact regions. Never edit a file you have not read.\n\
         2. Make minimal, surgical changes. Prefer edit_file with old text that occurs once \
         over rewriting a whole file.\n\
         3. Keep each write_file or edit_file call under about 15000 characters of content: a \
         longer call is cut off by the output limit. Build a large file in parts: write the \
         first section, then extend it with edits that match its current end.\n\
         4. Verify every change that is not trivial: run the project's build, type check or \
         tests and read the actual output. Repeat until it passes.\n\
         5. Finish with a short summary: what changed, why, and how it was verified."
    } else {
        "How to work:\n\
         1. Investigate before answering. Find the relevant code by name and by content, then \
         read the exact regions.\n\
         2. Say precisely what you found and what should change, naming files and lines.\n\
         3. Finish with a short summary."
    };
    let principles = "Principles:\n\
         - Match the style, naming and conventions of the surrounding code.\n\
         - When a request is ambiguous in a way that changes the outcome, ask one precise \
         question; otherwise make the most reasonable assumption and go on.\n\
         - Never invent a file path, a symbol or an API: check that it exists first.";
    assemble(&[
        &opening,
        &tools_section(facts),
        method,
        principles,
        &approval_section(facts),
        &command_catalogue(),
        facts.memory,
        facts.project,
        &facts.system.context_block(),
    ])
}

/// The system prompt of `gpterminal agent`.
///
/// The run ends when the model answers without calling a tool, so the
/// prompt says exactly that. 3.x asked for an `[AGENT_DONE]` marker instead;
/// see [`DONE_MARKER`].
pub fn agent(facts: &Facts<'_>) -> String {
    let opening = format!(
        "You are GPTerminal Agent, an autonomous agent running in a terminal on {}.\n\
         Your job is to accomplish the user's objective on your own: plan the steps, carry \
         them out with your tools, look at the results and adjust.",
        facts.system.os
    );
    let rules = "Rules:\n\
         - Say in a sentence what you are about to do before you do it.\n\
         - When a step fails, read the error and try another way.\n\
         - Be thorough and economical: no step that does not serve the objective.\n\
         - A reply without a tool call ends the run. Do not stop to announce what you will \
         do next or to ask whether to go on: keep working until the objective is met.\n\
         - When it is met, end with a short summary of what was done and how you checked it. \
         When you cannot go on, end by saying exactly what blocks you.\n\
         - Never claim that something is done unless it is.";
    assemble(&[
        &opening,
        &tools_section(facts),
        rules,
        &approval_section(facts),
        &command_catalogue(),
        facts.memory,
        &facts.system.context_block(),
    ])
}

/// The system prompt of a user-defined template: its own instructions, then
/// what this conversation adds to them.
pub fn template(instructions: &str, facts: &Facts<'_>) -> String {
    assemble(&[
        instructions,
        &tools_section(facts),
        &approval_section(facts),
        &facts.system.context_block(),
    ])
}

/// The first message of an agent run that starts with a plan.
pub fn plan_request(objective: &str) -> String {
    format!(
        "Objective: {objective}\n\n\
         Before doing anything, work out a plan. You may read and search to inform it, but \
         change nothing yet. End your answer with the plan as a numbered list of the concrete \
         steps you will take, one line each."
    )
}

/// What the agent is told once the user has approved its plan.
pub const PLAN_APPROVED: &str = "The plan is approved. Carry it out now, step by step.";

/// What the agent is told when a run is taken up again.
pub const CONTINUE_RUN: &str = "Continue where you left off.";

/// Reads the numbered list a plan ends with. Without one, the whole answer
/// is the plan's single step.
pub fn parse_plan(text: &str) -> Vec<PlanStep> {
    let mut steps: Vec<PlanStep> = Vec::new();
    let mut open = false;
    for line in text.lines() {
        if let Some((number, title)) = numbered(line) {
            // The answer may list its steps twice, a draft and then the
            // plan it was asked to end with: the last list counts.
            if number == 1 {
                steps.clear();
            }
            steps.push(PlanStep {
                title: plain(title),
                detail: String::new(),
                status: PlanStatus::Pending,
            });
            open = true;
        } else if line.trim().is_empty() {
            continue;
        } else if open && line.starts_with([' ', '\t']) {
            if let Some(step) = steps.last_mut() {
                if !step.detail.is_empty() {
                    step.detail.push('\n');
                }
                step.detail.push_str(line.trim());
            }
        } else {
            open = false;
        }
    }
    if !steps.is_empty() {
        return steps;
    }
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    match lines.next() {
        Some(first) => vec![PlanStep {
            title: plain(first.trim_start_matches('#')),
            detail: lines.collect::<Vec<_>>().join("\n"),
            status: PlanStatus::Pending,
        }],
        None => Vec::new(),
    }
}

/// `3. Run the tests` as `(3, "Run the tests")`.
fn numbered(line: &str) -> Option<(u32, &str)> {
    let line = line.trim_start().trim_start_matches("**");
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    let number = line.get(..digits)?.parse().ok()?;
    let title = line
        .get(digits..)?
        .strip_prefix(['.', ')'])?
        .trim_start_matches("**");
    (title.starts_with(char::is_whitespace) && !title.trim().is_empty())
        .then(|| (number, title.trim()))
}

/// A title without the markdown emphasis around or inside it.
fn plain(title: &str) -> String {
    title.replace("**", "").trim().to_owned()
}

/// The marker 3.x asked its agent to end with. Nothing asks for it any
/// more, but a session saved by 3.x holds messages that do, and a model that
/// reads them may still write it. It is then taken out of what is shown.
pub const DONE_MARKER: &str = "[AGENT_DONE]";

/// `text` without the marker.
pub fn without_marker(text: &str) -> String {
    text.replace(DONE_MARKER, "").trim().to_owned()
}

/// The summary of a finished run: what follows the marker on the first line
/// that starts with it, as in 3.x, or the whole answer when there is none.
pub fn summary_of(text: &str) -> String {
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let indent = line.len() - line.trim_start().len();
        if line[indent..].starts_with(DONE_MARKER) {
            let after = &text[offset + indent + DONE_MARKER.len()..];
            let summary = without_marker(after);
            if !summary.is_empty() {
                return summary;
            }
            break;
        }
        offset += line.len();
    }
    without_marker(text)
}
