//! What a tool may do under each approval mode, and how the user is asked.
//!
//! The mode decides one of three things for an action: it runs, the user is
//! asked, or it is refused. Asking goes through the [`Approver`] a front end
//! supplies; this crate never prompts. A command the local policy denied is
//! refused in every mode, and no answer changes that.

use std::path::PathBuf;

use async_trait::async_trait;
use gpterminal_core::settings::ApprovalMode;
use gpterminal_exec::{Decision, Sensitive, Verdict};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// Something a tool is about to do, as far as the approval modes tell
/// actions apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Reading files, searching them, a web search, a fetch of a public
    /// address.
    Read,
    /// A command line, by what the policy concluded about it.
    Command {
        decision: Decision,
        read_only: bool,
    },
    /// Creating or changing a file. `sensitive` says its content decides
    /// what gets executed later (`.git/`, `.env*`, shell startup files).
    FileWrite {
        sensitive: bool,
    },
    ExecuteCode,
    /// A call to an MCP tool; `read_only` is the server's own marking.
    Mcp {
        read_only: bool,
    },
    /// Saving or deleting a memory entry.
    Memory,
    /// A fetch that leads to a loopback, private or link-local address.
    PrivateFetch,
}

impl Action {
    pub fn command(verdict: &Verdict) -> Action {
        Action::Command {
            decision: verdict.decision(),
            read_only: verdict.is_read_only(),
        }
    }
}

/// What a mode does with an action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    Run,
    Ask,
    Refuse,
}

/// The approval matrix. Every tool consults it, and nothing else decides
/// whether a call may go ahead unasked.
pub fn gate(mode: ApprovalMode, action: Action) -> Gate {
    use ApprovalMode::{AutoEdit, Default, Plan, Yolo};
    match action {
        Action::Read
        | Action::Command {
            decision: Decision::Allowed,
            read_only: true,
        }
        | Action::Mcp { read_only: true } => Gate::Run,
        Action::Command {
            decision: Decision::Denied,
            ..
        } => Gate::Refuse,
        Action::Command { .. }
        | Action::FileWrite { sensitive: true }
        | Action::ExecuteCode
        | Action::Mcp { read_only: false }
        | Action::PrivateFetch => match mode {
            Plan => Gate::Refuse,
            Default | AutoEdit => Gate::Ask,
            Yolo => Gate::Run,
        },
        Action::FileWrite { sensitive: false } | Action::Memory => match mode {
            Plan => Gate::Refuse,
            Default => Gate::Ask,
            AutoEdit | Yolo => Gate::Run,
        },
    }
}

/// A command line waiting for the user's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandRequest {
    /// The policy's verdict on the line: the line itself, the decision and
    /// its reasons. A line that needs confirmation must not be approved by
    /// a default answer.
    pub verdict: Verdict,
    /// Where the line will run.
    pub cwd: PathBuf,
    /// The paths the policy saw the line reach outside the workspace, as
    /// written in the line.
    pub outside_paths: Vec<String>,
}

/// A file about to be created or changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileWriteRequest {
    /// From the workspace root, with links resolved.
    pub path: PathBuf,
    /// The file as it is now; `None` when it does not exist.
    pub before: Option<String>,
    pub after: String,
    /// The change as a unified diff in git's format.
    pub diff: String,
    /// Why the write is asked about even in a mode that writes unasked.
    pub sensitive: Option<Sensitive>,
}

impl FileWriteRequest {
    pub fn is_new_file(&self) -> bool {
        self.before.is_none()
    }
}

/// Source code about to be run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeRequest {
    /// `python`, `javascript`, `bash`, `ruby` or `go`.
    pub language: String,
    pub source: String,
    /// The interpreter that will run it.
    pub program: PathBuf,
    /// What the policy concluded about the source, when it is a shell
    /// script; no other language can be read by it.
    pub policy: Option<Verdict>,
}

/// A call to a tool of an MCP server.
#[derive(Debug, Clone, PartialEq)]
pub struct McpRequest {
    /// The name the model called the tool by.
    pub tool: String,
    pub server: String,
    pub arguments: Value,
}

/// A change to the memory that later conversations are given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryRequest {
    Save { key: String, value: String },
    Delete { key: String },
}

/// A fetch that leaves the public internet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchRequest {
    pub url: String,
    /// The loopback, private or link-local host the URL or a redirect led
    /// to.
    pub host: String,
}

/// What the user is asked to allow.
#[derive(Debug, Clone, PartialEq)]
pub enum ApprovalRequest {
    Command(CommandRequest),
    FileWrite(FileWriteRequest),
    Code(CodeRequest),
    Mcp(McpRequest),
    Memory(MemoryRequest),
    PrivateFetch(FetchRequest),
}

impl ApprovalRequest {
    /// The question every front end asks about the request, so that the
    /// same request reads the same in the full-screen UI and inline.
    pub fn question(&self) -> String {
        match self {
            ApprovalRequest::Command(_) => "Run it?".to_owned(),
            ApprovalRequest::FileWrite(write) if write.is_new_file() => {
                format!("Create {}?", write.path.display())
            }
            ApprovalRequest::FileWrite(write) => {
                format!("Write changes to {}?", write.path.display())
            }
            ApprovalRequest::Code(code) => format!("Run this {} code?", code.language),
            ApprovalRequest::Mcp(call) => format!("Call {} of {}?", call.tool, call.server),
            ApprovalRequest::Memory(MemoryRequest::Save { .. }) => {
                "Save this to memory?".to_owned()
            }
            ApprovalRequest::Memory(MemoryRequest::Delete { key }) => {
                format!("Delete {key} from memory?")
            }
            ApprovalRequest::PrivateFetch(fetch) => format!("Fetch from {}?", fetch.host),
        }
    }

    /// What answering "always" would cover from now on, or `None` when the
    /// request has to be answered each time: a command the policy wants
    /// confirmed, a write to a sensitive path, code, a private address.
    pub fn always(&self) -> Option<AlwaysScope> {
        match self {
            ApprovalRequest::Command(request) => request
                .verdict
                .is_allowed()
                .then_some(AlwaysScope::AllowedCommands),
            ApprovalRequest::FileWrite(request) => request
                .sensitive
                .is_none()
                .then_some(AlwaysScope::FileWrites),
            ApprovalRequest::Mcp(request) => Some(AlwaysScope::McpTool(request.tool.clone())),
            ApprovalRequest::Memory(_) => Some(AlwaysScope::Memory),
            ApprovalRequest::Code(_) | ApprovalRequest::PrivateFetch(_) => None,
        }
    }
}

/// What stops being asked about, until the session ends, after an answer of
/// "always".
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AlwaysScope {
    /// Commands the policy allows. One it wants confirmed is still asked
    /// about, and one it denies is still refused.
    AllowedCommands,
    /// File writes, except to sensitive paths.
    FileWrites,
    /// Calls to this one MCP tool.
    McpTool(String),
    /// Memory saves and deletes.
    Memory,
}

impl AlwaysScope {
    /// The scope in words, for the label of the "always" choice.
    pub fn describe(&self) -> String {
        match self {
            AlwaysScope::AllowedCommands => {
                "commands the policy allows, for this session".to_owned()
            }
            AlwaysScope::FileWrites => "file writes, for this session".to_owned(),
            AlwaysScope::McpTool(tool) => format!("the tool {tool}, for this session"),
            AlwaysScope::Memory => "memory changes, for this session".to_owned(),
        }
    }
}

/// The user's answer to an [`ApprovalRequest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Approval {
    Yes,
    /// Yes, and do not ask again within [`ApprovalRequest::always`]. For a
    /// request that offers no such scope it means yes, once.
    Always,
    No,
}

/// Asks the user. A front end implements it with its own prompt: a card in
/// the full-screen UI, a line on the terminal, a frame of the serve
/// protocol.
#[async_trait]
pub trait Approver: Send + Sync {
    /// Anything but a clear yes is [`Approval::No`]: an unreadable answer,
    /// end of input, no terminal to ask on. When `cancel` fires the caller
    /// stops waiting and the prompt should be taken down.
    async fn approve(&self, request: &ApprovalRequest, cancel: &CancellationToken) -> Approval;
}

#[cfg(test)]
mod tests {
    use gpterminal_exec::classify;

    use super::Gate::{Ask, Refuse, Run};
    use super::*;

    const fn command(decision: Decision, read_only: bool) -> Action {
        Action::Command {
            decision,
            read_only,
        }
    }

    /// What each approval mode does with each action, one row per action,
    /// in the order of
    /// [`ApprovalMode::ALL`]: plan, default, auto-edit, yolo.
    const MATRIX: [(Action, [Gate; 4]); 12] = [
        (Action::Read, [Run, Run, Run, Run]),
        (command(Decision::Allowed, true), [Run, Run, Run, Run]),
        (command(Decision::Allowed, false), [Refuse, Ask, Ask, Run]),
        (
            command(Decision::NeedsConfirm, false),
            [Refuse, Ask, Ask, Run],
        ),
        (
            command(Decision::Denied, false),
            [Refuse, Refuse, Refuse, Refuse],
        ),
        (
            Action::FileWrite { sensitive: false },
            [Refuse, Ask, Run, Run],
        ),
        (
            Action::FileWrite { sensitive: true },
            [Refuse, Ask, Ask, Run],
        ),
        (Action::ExecuteCode, [Refuse, Ask, Ask, Run]),
        (Action::Mcp { read_only: true }, [Run, Run, Run, Run]),
        (Action::Mcp { read_only: false }, [Refuse, Ask, Ask, Run]),
        (Action::Memory, [Refuse, Ask, Run, Run]),
        (Action::PrivateFetch, [Refuse, Ask, Ask, Run]),
    ];

    #[test]
    fn every_cell_of_the_matrix() {
        assert_eq!(
            ApprovalMode::ALL,
            [
                ApprovalMode::Plan,
                ApprovalMode::Default,
                ApprovalMode::AutoEdit,
                ApprovalMode::Yolo
            ]
        );
        for (action, expected) in MATRIX {
            for (&mode, expected) in ApprovalMode::ALL.iter().zip(expected) {
                assert_eq!(gate(mode, action), expected, "{action:?} in {mode:?}");
            }
        }
    }

    #[test]
    fn a_read_only_mark_counts_only_on_an_allowed_command() {
        for &mode in ApprovalMode::ALL {
            assert_eq!(gate(mode, command(Decision::Denied, true)), Refuse);
            assert_eq!(
                gate(mode, command(Decision::NeedsConfirm, true)),
                gate(mode, command(Decision::NeedsConfirm, false))
            );
        }
    }

    #[test]
    fn a_verdict_maps_to_the_command_row_it_belongs_to() {
        for (line, decision, read_only) in [
            ("ls -la", Decision::Allowed, true),
            ("touch notes.txt", Decision::Allowed, false),
            ("sudo make install", Decision::NeedsConfirm, false),
            ("rm -rf /", Decision::Denied, false),
        ] {
            assert_eq!(
                Action::command(&classify(line)),
                command(decision, read_only),
                "{line}"
            );
        }
    }

    fn command_request(line: &str) -> ApprovalRequest {
        ApprovalRequest::Command(CommandRequest {
            verdict: classify(line),
            cwd: PathBuf::from("."),
            outside_paths: Vec::new(),
        })
    }

    fn write_request(sensitive: Option<Sensitive>) -> ApprovalRequest {
        ApprovalRequest::FileWrite(FileWriteRequest {
            path: PathBuf::from("a.txt"),
            before: None,
            after: String::new(),
            diff: String::new(),
            sensitive,
        })
    }

    #[test]
    fn always_is_offered_with_a_scope_and_never_for_what_must_be_confirmed() {
        assert_eq!(
            command_request("touch notes.txt").always(),
            Some(AlwaysScope::AllowedCommands)
        );
        assert_eq!(command_request("sudo make install").always(), None);
        assert_eq!(write_request(None).always(), Some(AlwaysScope::FileWrites));
        assert_eq!(write_request(Some(Sensitive::EnvFile)).always(), None);
        assert_eq!(
            ApprovalRequest::Mcp(McpRequest {
                tool: "search_issues".into(),
                server: "tracker".into(),
                arguments: Value::Null,
            })
            .always(),
            Some(AlwaysScope::McpTool("search_issues".into()))
        );
        assert_eq!(
            ApprovalRequest::Memory(MemoryRequest::Delete { key: "k".into() }).always(),
            Some(AlwaysScope::Memory)
        );
        assert_eq!(
            ApprovalRequest::Code(CodeRequest {
                language: "python".into(),
                source: "print(1)".into(),
                program: PathBuf::from("python3"),
                policy: None,
            })
            .always(),
            None
        );
        assert_eq!(
            ApprovalRequest::PrivateFetch(FetchRequest {
                url: "http://localhost:3000".into(),
                host: "localhost".into(),
            })
            .always(),
            None
        );
    }

    #[test]
    fn every_scope_says_what_it_covers_and_until_when() {
        for (scope, words) in [
            (
                AlwaysScope::AllowedCommands,
                "commands the policy allows, for this session",
            ),
            (AlwaysScope::FileWrites, "file writes, for this session"),
            (
                AlwaysScope::McpTool("close_issue".into()),
                "the tool close_issue, for this session",
            ),
            (AlwaysScope::Memory, "memory changes, for this session"),
        ] {
            assert_eq!(scope.describe(), words);
        }
    }

    #[test]
    fn a_new_file_is_one_without_a_before_image() {
        let ApprovalRequest::FileWrite(new) = write_request(None) else {
            unreachable!()
        };
        assert!(new.is_new_file());
        let existing_but_empty = FileWriteRequest {
            before: Some(String::new()),
            ..new
        };
        assert!(!existing_but_empty.is_new_file());
    }
}
