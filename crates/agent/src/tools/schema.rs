//! What the model is told about each tool.
//!
//! Tool and parameter names are part of the saved-session format and of the
//! serve protocol; they are the ones 3.x used. The descriptions state what
//! this build does on this machine: the interpreter that will run a command,
//! the languages that have an interpreter installed, whether the user is
//! asked first.

use gpterminal_ai::ToolDef;
use gpterminal_core::settings::ApprovalMode;
use gpterminal_exec::MAX_OUTPUT_CHARS;
use serde_json::{Value, json};

use super::Tools;
use crate::approval::{Action, Gate, gate};
use crate::toolbox::BUILTIN_TOOLS;

/// The tools that can run under `mode`, built-in ones first in their fixed
/// order, then the MCP tools in the order their registry gives them.
pub(super) fn definitions(tools: &Tools, mode: ApprovalMode) -> Vec<ToolDef> {
    let mut offered: Vec<ToolDef> = BUILTIN_TOOLS
        .into_iter()
        .filter_map(|name| builtin(tools, mode, name))
        .collect();
    let Some(mcp) = &tools.mcp else {
        return offered;
    };
    for tool in mcp.tools() {
        let runs =
            tool.read_only || (tools.writable && can_run(mode, Action::Mcp { read_only: false }));
        // A call by a built-in's name goes to the built-in, whether that
        // one is offered here or not, and a second tool of a name could
        // never be called; providers reject a request that holds one.
        let taken = BUILTIN_TOOLS.contains(&tool.name.as_str())
            || offered.iter().any(|known| known.name == tool.name);
        if runs && !taken {
            offered.push(ToolDef::new(tool.name, tool.description, tool.parameters));
        }
    }
    offered
}

fn can_run(mode: ApprovalMode, action: Action) -> bool {
    gate(mode, action) != Gate::Refuse
}

/// The definition of a built-in tool, or `None` when it cannot run in this
/// session under `mode`.
fn builtin(tools: &Tools, mode: ApprovalMode, name: &str) -> Option<ToolDef> {
    let changes = |action| tools.writable && can_run(mode, action);
    let asks = |action| gate(mode, action) == Gate::Ask;
    let (description, parameters) = match name {
        "read_file" => (
            "Read a local text file from the current working directory. Use this for source \
             files, logs, configs, markdown, and other text files. The result starts with the \
             line range returned and the file's total line count. For large files, use offset \
             and limit (1-indexed lines) to page through specific sections instead of reading \
             the whole file at once."
                .to_owned(),
            object(
                json!({
                    "path": string("Path to the file, relative to the current working directory."),
                    "offset": integer(
                        "Optional 1-indexed line number to start reading from. Defaults to the \
                         first line."
                    ),
                    "limit": integer(
                        "Optional maximum number of lines to read starting at offset."
                    ),
                }),
                &["path"],
            ),
        ),
        // 3.x sent this schema without a `required` key, and so does this.
        "list_directory" => (
            "List files and directories inside the current working directory. Use this to \
             explore the workspace structure."
                .to_owned(),
            json!({
                "type": "object",
                "properties": {
                    "path": string(
                        "Directory path to list, relative to the current working directory. \
                         Defaults to the current working directory when omitted."
                    ),
                },
            }),
        ),
        "search_text" => (
            "Search for text in files inside the current working directory with a regular \
             expression (ripgrep-style matching). Use this to find code, symbols, or config \
             values. Files ignored by .gitignore and binary files are skipped. Matches come \
             back as path:line:text."
                .to_owned(),
            object(
                json!({
                    "pattern": string("Text or regex pattern to search for."),
                    "path": string(
                        "Path to search inside, relative to the current working directory. \
                         Defaults to the current working directory when omitted."
                    ),
                }),
                &["pattern"],
            ),
        ),
        "glob" => (
            "Find files by name pattern, fast. Use this to discover files (e.g. all Go files, \
             all configs) before reading them. Supports * and ** wildcards and brace \
             expansion, e.g. \"**/*.go\", \"src/**/*.{ts,tsx}\". Hidden directories are \
             searched only when the pattern names them, e.g. \".github/**\"."
                .to_owned(),
            object(
                json!({
                    "pattern": string(
                        "Glob pattern, relative to the current working directory. Supports **, \
                         *, ?, and {a,b} groups."
                    ),
                    "path": string(
                        "Directory to search in, relative to the current working directory. \
                         Defaults to the current working directory when omitted."
                    ),
                }),
                &["pattern"],
            ),
        ),
        "web_search" if tools.web.is_some() => (
            "Search the web using DuckDuckGo and return the top results. Use this to find \
             current information, documentation, or answers not available locally."
                .to_owned(),
            object(json!({ "query": string("The search query.") }), &["query"]),
        ),
        "fetch_url" if tools.web.is_some() => (
            "Fetch a web page or API endpoint and return its text content. Use this to read \
             documentation, articles, or API responses from a known URL."
                .to_owned(),
            object(
                json!({ "url": string("The URL to fetch (http or https).") }),
                &["url"],
            ),
        ),
        "save_memory" if changes(Action::Memory) => (
            "Save a fact or preference to persistent memory so it can be recalled in future \
             conversations. Use this to remember the user's project context, preferences, tech \
             stack, or any important detail they mention."
                .to_owned(),
            object(
                json!({
                    "key": string(
                        "A short descriptive label for this memory (e.g. \"preferred_language\", \
                         \"project_goal\", \"user_name\")."
                    ),
                    "value": string("The fact or detail to remember."),
                }),
                &["key", "value"],
            ),
        ),
        "delete_memory" if changes(Action::Memory) => (
            "Delete a previously saved memory by key.".to_owned(),
            object(
                json!({ "key": string("The key of the memory to delete.") }),
                &["key"],
            ),
        ),
        "run_command" => (
            run_command_description(tools, mode),
            object(
                json!({
                    "command": string(&format!(
                        "A command line for {}.",
                        tools.interpreter().name()
                    )),
                }),
                &["command"],
            ),
        ),
        "execute_code" if changes(Action::ExecuteCode) && !tools.interpreters.is_empty() => {
            let languages = tools.interpreters.names().join(", ");
            let approval = if asks(Action::ExecuteCode) {
                " The user is shown the code and must approve before it runs."
            } else {
                ""
            };
            (
                format!(
                    "Write and execute a code snippet locally. Supported languages: \
                     {languages}. Returns the output and the exit code.{approval}"
                ),
                object(
                    json!({
                        "language": string(&format!("One of: {languages}.")),
                        "code": string("The source code to execute."),
                    }),
                    &["language", "code"],
                ),
            )
        }
        "write_file" if changes(Action::FileWrite { sensitive: false }) => {
            let approval = if asks(Action::FileWrite { sensitive: false }) {
                " The user will see a diff and must approve the write before it is applied."
            } else {
                ""
            };
            (
                format!(
                    "Write or overwrite a text file inside the current working \
                     directory.{approval} Prefer edit_file for targeted changes to existing \
                     files."
                ),
                object(
                    json!({
                        "path": string("File path relative to the current working directory."),
                        "content": string("The full file contents to write."),
                    }),
                    &["path", "content"],
                ),
            )
        }
        "edit_file" if changes(Action::FileWrite { sensitive: false }) => (
            "Apply targeted edits to an existing file using search-and-replace operations. \
             Each operation finds an exact match of old_text and replaces it with new_text. \
             Safer and more efficient than write_file for modifying existing files."
                .to_owned(),
            object(
                json!({
                    "path": string("File path relative to the current working directory."),
                    "edits": {
                        "type": "array",
                        "description": "List of search-and-replace operations to apply in order.",
                        "items": object(
                            json!({
                                "old_text": string(
                                    "Exact text to find in the file. Must match uniquely."
                                ),
                                "new_text": string("Replacement text."),
                            }),
                            &["old_text", "new_text"],
                        ),
                    },
                }),
                &["path", "edits"],
            ),
        ),
        _ => return None,
    };
    Some(ToolDef::new(name, description, parameters))
}

fn run_command_description(tools: &Tools, mode: ApprovalMode) -> String {
    let interpreter = tools.interpreter().name();
    let unasked = Action::Command {
        decision: gpterminal_exec::Decision::Allowed,
        read_only: false,
    };
    let rule = if !tools.writable {
        "Only commands that inspect state can run in this session, such as git status, git \
         diff, rg, ls, find, cat, pwd, uname, ps and whoami."
    } else {
        match gate(mode, unasked) {
            Gate::Refuse => {
                "Only commands that inspect state run in plan mode; describe any other command \
                 in your plan."
            }
            Gate::Ask => {
                "Commands that only inspect state run directly. Commands that modify files or \
                 run project tasks require user approval before execution."
            }
            Gate::Run => {
                "Commands run without asking the user. The local safety policy still refuses \
                 destructive ones."
            }
        }
    };
    let limit = match tools.command_timeout {
        Some(limit) => format!(" A command is stopped after {} seconds.", limit.as_secs()),
        None => String::new(),
    };
    format!(
        "Run a command line with {interpreter} from the current working directory. Pipes, \
         redirection and globs work. {rule} A line that is only a cd changes the working \
         directory for later calls. Output longer than {MAX_OUTPUT_CHARS} characters is cut \
         in the middle.{limit}"
    )
}

fn object(properties: Value, required: &[&str]) -> Value {
    json!({ "type": "object", "properties": properties, "required": required })
}

fn string(description: &str) -> Value {
    json!({ "type": "string", "description": description })
}

fn integer(description: &str) -> Value {
    json!({ "type": "integer", "description": description })
}
