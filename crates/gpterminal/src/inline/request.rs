//! How each kind of approval request is shown: the card above the question.
//!
//! What the user says yes to is exactly what stands on the card. A command
//! is never shortened, code is shown whole, a private address names its
//! host. Only a long diff is cut, and then the card says by how much and
//! the prompt offers the rest.

use std::path::Path;

use gpterminal_agent::approval::{
    ApprovalRequest, CodeRequest, CommandRequest, FetchRequest, FileWriteRequest, McpRequest,
    MemoryRequest,
};
use gpterminal_ai::assist::Assessment;
use gpterminal_core::settings::ThemeMode;
use gpterminal_exec::{Decision, Verdict};
use gpterminal_ui::Caps;
use gpterminal_ui::components::{CommandCard, Look, Policy, Render};
use gpterminal_ui::diff::{self, Gutter};
use gpterminal_ui::highlight;
use gpterminal_ui::layout::{self, Breaks};
use gpterminal_ui::style::Role;
use ratatui::text::{Line, Span};
use serde_json::Value;

/// The rows of a diff shown before the question. A longer one keeps its
/// first rows and the prompt offers the whole.
const DIFF_ROWS: usize = 40;

const INDENT: &str = "  ";

/// What a card is drawn with: stderr as it is now.
pub(super) struct Canvas {
    pub look: Look,
    pub caps: Caps,
    pub mode: ThemeMode,
}

pub(super) struct Card {
    pub lines: Vec<Line<'static>>,
    /// The rows of a long diff that `lines` leaves out.
    pub rest: Vec<Line<'static>>,
    pub question: String,
    /// Enter may say yes: only for a command the policy allows as it is.
    pub enter_approves: bool,
    /// The command line a model can be asked to explain.
    pub command: Option<String>,
}

impl Card {
    /// A card with no question yet: [`card`] puts in the one the request
    /// asks.
    fn new(lines: Vec<Line<'static>>) -> Card {
        Card {
            lines,
            rest: Vec::new(),
            question: String::new(),
            enter_approves: false,
            command: None,
        }
    }
}

pub(super) fn card(request: &ApprovalRequest, canvas: &Canvas) -> Card {
    let card = match request {
        ApprovalRequest::Command(request) => command(request, canvas),
        ApprovalRequest::FileWrite(request) => file_write(request, canvas),
        ApprovalRequest::Code(request) => code(request, canvas),
        ApprovalRequest::Mcp(request) => mcp(request, canvas),
        ApprovalRequest::Memory(request) => memory(request, canvas),
        ApprovalRequest::PrivateFetch(request) => private_fetch(request, canvas),
    };
    Card {
        question: request.question(),
        ..card
    }
}

fn policy_of(verdict: &Verdict) -> Policy {
    match verdict.decision() {
        Decision::Allowed if verdict.is_read_only() => Policy::ReadOnly,
        Decision::Allowed => Policy::Allowed,
        Decision::NeedsConfirm => Policy::NeedsConfirmation,
        Decision::Denied => Policy::Blocked,
    }
}

fn command_card(line: &str, verdict: &Verdict, look: &Look) -> Vec<Line<'static>> {
    CommandCard::new(line)
        .policy(policy_of(verdict), verdict.reasons().iter().cloned())
        .render(look)
        .lines
}

/// `  label  value`, in the manner of the command card's own rows.
fn labelled(label: &str, value: impl Into<String>, look: &Look) -> Vec<Line<'static>> {
    let lead = format!("{label}  ");
    let hang = INDENT.len() + layout::width(&lead);
    let line = Line::from(vec![
        Span::raw(INDENT),
        Span::styled(lead, look.style(Role::Dim)),
        Span::raw(value.into()),
    ]);
    layout::wrap_line(&line, look.width(), hang, Breaks::Words)
}

/// Rows set in from the left edge like the rest of a card, behind `lead`.
fn set_in(rows: Vec<Line<'static>>, lead: &Span<'static>) -> Vec<Line<'static>> {
    rows.into_iter()
        .map(|mut row| {
            row.spans.insert(0, lead.clone());
            row
        })
        .collect()
}

/// The stream's capabilities with `columns` fewer to draw in, also where
/// that leaves fewer than the narrowest terminal has: the lead that takes
/// them is added to every row. What is not a terminal has no width to fit,
/// and its lines are left as long as the renderers let them be.
fn narrowed(caps: &Caps, columns: usize) -> Caps {
    let taken = u16::try_from(columns).unwrap_or(u16::MAX);
    let width = if caps.tty {
        caps.width.saturating_sub(taken)
    } else {
        Caps::MAX_WIDTH
    };
    Caps { width, ..*caps }
}

/// Source text behind a dim rule, as a fenced block of an answer is drawn.
fn source_block(source: &str, language: &str, canvas: &Canvas) -> Vec<Line<'static>> {
    let rule = format!("{INDENT}{} ", canvas.look.glyphs.vertical_rule);
    let room = narrowed(&canvas.caps, layout::width(&rule));
    let lead = Span::styled(rule, canvas.look.style(Role::Dim));
    set_in(
        highlight::highlight(source, language, &room, canvas.mode),
        &lead,
    )
}

fn is_elsewhere(cwd: &Path) -> bool {
    std::env::current_dir().is_ok_and(|here| here != cwd)
}

fn command(request: &CommandRequest, canvas: &Canvas) -> Card {
    let look = &canvas.look;
    let verdict = &request.verdict;
    let mut lines = command_card(verdict.command(), verdict, look);
    // Only when it is not where the user stands: `rm -rf build` is another
    // command in another directory.
    if is_elsewhere(&request.cwd) {
        lines.extend(labelled("in", request.cwd.display().to_string(), look));
    }
    if !request.outside_paths.is_empty() {
        lines.extend(labelled(
            "outside the workspace",
            request.outside_paths.join(", "),
            look,
        ));
    }
    Card {
        enter_approves: verdict.is_allowed(),
        command: Some(verdict.command().to_owned()),
        ..Card::new(lines)
    }
}

fn file_write(request: &FileWriteRequest, canvas: &Canvas) -> Card {
    let look = &canvas.look;
    let path = request.path.display().to_string();
    let files = diff::parse(&request.diff);
    let rows = if files.is_empty() {
        vec![Line::from(Span::styled(
            path.clone(),
            look.style(Role::Strong),
        ))]
    } else {
        let room = narrowed(&canvas.caps, INDENT.len());
        diff::render(&files, &room, canvas.mode, Gutter::Signs)
    };
    let mut lines = set_in(rows, &Span::raw(INDENT));
    // Cutting a diff to save two rows would cost a key press to get them
    // back.
    let rest = if lines.len() > DIFF_ROWS + DIFF_ROWS / 4 {
        lines.split_off(DIFF_ROWS)
    } else {
        Vec::new()
    };
    if !rest.is_empty() {
        // Rows, which is what is counted: a line of the file too long for
        // the terminal takes several.
        lines.push(Line::from(vec![
            Span::raw(INDENT),
            Span::styled(
                format!("{} {} more rows", look.glyphs.ellipsis, rest.len()),
                look.style(Role::Dim),
            ),
        ]));
    }
    if let Some(sensitive) = request.sensitive {
        let line = Line::from(vec![
            Span::raw(INDENT),
            Span::styled(look.glyphs.caution, look.style(Role::Caution)),
            Span::raw(format!(" sensitive path: {sensitive}")),
        ]);
        lines.extend(layout::wrap_line(
            &line,
            look.width(),
            INDENT.len() + 2,
            Breaks::Words,
        ));
    }
    Card {
        rest,
        ..Card::new(lines)
    }
}

fn code(request: &CodeRequest, canvas: &Canvas) -> Card {
    let look = &canvas.look;
    let mut lines = match &request.policy {
        // A shell script is a command line: it gets the card of one, with
        // what the policy read in it.
        Some(verdict) => command_card(&request.source, verdict, look),
        None => source_block(&request.source, &request.language, canvas),
    };
    lines.extend(labelled(
        "runs with",
        request.program.display().to_string(),
        look,
    ));
    Card::new(lines)
}

fn mcp(request: &McpRequest, canvas: &Canvas) -> Card {
    let look = &canvas.look;
    let mut lines = labelled(
        "tool",
        format!("{} of the MCP server {}", request.tool, request.server),
        look,
    );
    let empty = match &request.arguments {
        Value::Null => true,
        Value::Object(fields) => fields.is_empty(),
        _ => false,
    };
    if !empty {
        // Serialising a JSON value cannot fail.
        let arguments = serde_json::to_string_pretty(&request.arguments).unwrap_or_default();
        lines.extend(source_block(&arguments, "json", canvas));
    }
    Card::new(lines)
}

fn memory(request: &MemoryRequest, canvas: &Canvas) -> Card {
    let look = &canvas.look;
    match request {
        MemoryRequest::Save { key, value } => {
            Card::new(labelled("remember", format!("{key} = {value}"), look))
        }
        MemoryRequest::Delete { key } => Card::new(labelled("forget", key, look)),
    }
}

fn private_fetch(request: &FetchRequest, canvas: &Canvas) -> Card {
    let look = &canvas.look;
    let mut lines = labelled("fetch", &request.url, look);
    lines.extend(labelled(
        "host",
        format!(
            "{}, a loopback, private or link-local address",
            request.host
        ),
        look,
    ));
    Card::new(lines)
}

/// The rows a model's opinion adds under the card of `command`: the
/// advisory line of the command card, without the rows already on screen.
pub(super) fn advisory(command: &str, assessment: &Assessment, look: &Look) -> Vec<Line<'static>> {
    let mut opinion = assessment.summary.clone();
    if !assessment.risks.is_empty() {
        opinion.push_str(&format!("; risks: {}", assessment.risks.join(", ")));
    }
    let shown = CommandCard::new(command).render(look).lines.len();
    let mut lines = CommandCard::new(command)
        .advisory(assessment.score, assessment.level().as_str(), opinion)
        .render(look)
        .lines;
    lines.drain(..shown.min(lines.len()));
    lines
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use gpterminal_core::diff::unified;
    use gpterminal_exec::{Sensitive, classify};
    use gpterminal_ui::ColorLevel;
    use serde_json::json;

    use super::*;

    fn canvas(columns: u16) -> Canvas {
        let caps = Caps::new(ColorLevel::None, true, Some(columns), true);
        Canvas {
            look: Look::new(&caps, ThemeMode::Auto),
            caps,
            mode: ThemeMode::Auto,
        }
    }

    fn rows(lines: &[Line<'_>]) -> Vec<String> {
        lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect()
            })
            .collect()
    }

    fn command_request(line: &str) -> CommandRequest {
        CommandRequest {
            verdict: classify(line),
            cwd: std::env::current_dir().expect("a working directory"),
            outside_paths: Vec::new(),
        }
    }

    #[test]
    fn a_command_shows_the_line_the_verdict_and_what_it_reaches() {
        let card = super::card(
            &ApprovalRequest::Command((command_request("touch notes.txt")).clone()),
            &canvas(80),
        );
        assert_eq!(
            rows(&card.lines),
            ["  $ touch notes.txt", "  risk  allowed"]
        );
        assert_eq!(card.question, "Run it?");
        assert!(card.enter_approves);
        assert_eq!(card.command.as_deref(), Some("touch notes.txt"));

        let elsewhere = CommandRequest {
            cwd: PathBuf::from("/somewhere/else"),
            outside_paths: vec!["/etc/motd".into(), "../sibling".into()],
            ..command_request("sudo cp notes.txt /etc/motd ../sibling")
        };
        let card = super::card(&ApprovalRequest::Command((elsewhere).clone()), &canvas(80));
        let shown = rows(&card.lines);
        assert_eq!(shown[0], "  $ sudo cp notes.txt /etc/motd ../sibling");
        assert!(
            shown[1].starts_with("  risk  needs confirmation: "),
            "{shown:?}"
        );
        assert_eq!(
            shown[2..],
            [
                "  in  /somewhere/else",
                "  outside the workspace  /etc/motd, ../sibling"
            ]
        );
        assert!(
            !card.enter_approves,
            "Enter never runs what the policy wants confirmed"
        );
    }

    fn write_request(path: &str, before: Option<&str>, after: &str) -> FileWriteRequest {
        FileWriteRequest {
            path: PathBuf::from(path),
            before: before.map(str::to_owned),
            after: after.to_owned(),
            diff: unified(Path::new(path), before, Some(after)),
            sensitive: None,
        }
    }

    #[test]
    fn a_write_shows_its_diff_and_marks_a_new_file_and_a_sensitive_path() {
        let changed = write_request("src/lib.rs", Some("one\ntwo\n"), "one\n2\n");
        let card = super::card(&ApprovalRequest::FileWrite((changed).clone()), &canvas(80));
        let shown = rows(&card.lines);
        assert_eq!(shown[0], "  src/lib.rs  +1 \u{2212}1");
        assert!(shown.contains(&"  -two".to_owned()), "{shown:?}");
        assert!(shown.contains(&"  +2".to_owned()), "{shown:?}");
        assert_eq!(card.question, "Write changes to src/lib.rs?");
        assert!(!card.enter_approves, "Enter never approves a write");
        assert_eq!(card.rest, Vec::<Line>::new());

        let created = FileWriteRequest {
            sensitive: Some(Sensitive::EnvFile),
            ..write_request(".env", None, "TOKEN=1\n")
        };
        let card = super::card(&ApprovalRequest::FileWrite((created).clone()), &canvas(80));
        let shown = rows(&card.lines);
        assert_eq!(shown[0], "  .env  new file  +1");
        assert_eq!(
            shown.last().map(String::as_str),
            Some("  ! sensitive path: an environment file")
        );
        assert_eq!(card.question, "Create .env?");
    }

    #[test]
    fn a_long_diff_shows_its_start_and_keeps_the_rest_for_the_asking() {
        let after: String = (1..=200).map(|n| format!("line {n}\n")).collect();
        let card = super::card(
            &ApprovalRequest::FileWrite((write_request("big.txt", None, &after)).clone()),
            &canvas(80),
        );
        let shown = rows(&card.lines);
        assert_eq!(shown.len(), DIFF_ROWS + 1);
        // The title, the hunk header and 200 added lines.
        assert_eq!(card.rest.len(), 202 - DIFF_ROWS);
        assert_eq!(
            shown.last().map(String::as_str),
            Some(format!("  … {} more rows", 202 - DIFF_ROWS).as_str())
        );
        assert_eq!(
            rows(&card.rest).last().map(String::as_str),
            Some("  +line 200")
        );

        // A diff a little over the limit is shown whole.
        let after: String = (1..=DIFF_ROWS).map(|n| format!("line {n}\n")).collect();
        let card = super::card(
            &ApprovalRequest::FileWrite((write_request("fits.txt", None, &after)).clone()),
            &canvas(80),
        );
        assert_eq!(card.lines.len(), DIFF_ROWS + 2);
        assert_eq!(card.rest, Vec::<Line>::new());
    }

    #[test]
    fn on_the_narrowest_terminal_no_row_of_a_card_is_wider_than_it() {
        let narrow = canvas(Caps::MIN_WIDTH);
        let after: String = (1..=500)
            .map(|n| format!("line number {n} of this file\n"))
            .collect();
        let write = file_write(&write_request("big.txt", None, &after), &narrow);
        let python = code(
            &CodeRequest {
                language: "python".into(),
                source: "print('a line of code that is longer than the terminal')\n".into(),
                program: PathBuf::from("/usr/bin/python3"),
                policy: None,
            },
            &narrow,
        );
        let call = mcp(
            &McpRequest {
                tool: "create_issue".into(),
                server: "tracker".into(),
                arguments: json!({ "title": "A title that does not fit the terminal either" }),
            },
            &narrow,
        );
        for card in [&write, &python, &call] {
            for row in card.lines.iter().chain(&card.rest) {
                assert!(
                    layout::line_width(row) <= usize::from(Caps::MIN_WIDTH),
                    "{row}"
                );
            }
        }

        // Every line of the file takes two rows here, and what the card
        // leaves out is counted as what it is.
        assert!(write.rest.len() > 500, "{}", write.rest.len());
        assert_eq!(
            rows(&write.lines).last(),
            Some(&format!("  … {} more rows", write.rest.len()))
        );
    }

    #[test]
    fn code_is_shown_whole_with_what_runs_it() {
        let python = CodeRequest {
            language: "python".into(),
            source: "import os\nprint(os.getcwd())\n".into(),
            program: PathBuf::from("/usr/bin/python3"),
            policy: None,
        };
        let card = super::card(&ApprovalRequest::Code((python).clone()), &canvas(80));
        assert_eq!(
            rows(&card.lines),
            [
                "  │ import os",
                "  │ print(os.getcwd())",
                "  runs with  /usr/bin/python3"
            ]
        );
        assert_eq!(card.question, "Run this python code?");
        assert!(!card.enter_approves);
        assert_eq!(card.command, None);

        let script = CodeRequest {
            language: "bash".into(),
            source: "sudo true\necho done".into(),
            program: PathBuf::from("/bin/bash"),
            policy: Some(classify("sudo true\necho done")),
        };
        let card = super::card(&ApprovalRequest::Code((script).clone()), &canvas(80));
        let shown = rows(&card.lines);
        assert_eq!(shown[..2], ["  $ sudo true", "    echo done"]);
        assert!(
            shown[2].starts_with("  risk  needs confirmation"),
            "{shown:?}"
        );
        assert_eq!(shown[3], "  runs with  /bin/bash");
        assert!(
            !card.enter_approves,
            "code is never run on Enter, whatever the policy read in it"
        );
    }

    #[test]
    fn an_mcp_call_names_its_server_and_shows_its_arguments() {
        let call = McpRequest {
            tool: "create_issue".into(),
            server: "tracker".into(),
            arguments: json!({ "title": "Crash on start" }),
        };
        let card = super::card(&ApprovalRequest::Mcp((call).clone()), &canvas(80));
        assert_eq!(
            rows(&card.lines),
            [
                "  tool  create_issue of the MCP server tracker",
                "  │ {",
                "  │   \"title\": \"Crash on start\"",
                "  │ }"
            ]
        );
        assert_eq!(card.question, "Call create_issue of tracker?");

        let bare = McpRequest {
            arguments: json!({}),
            ..call
        };
        assert_eq!(mcp(&bare, &canvas(80)).lines.len(), 1);
    }

    #[test]
    fn a_memory_change_and_a_private_fetch_say_what_they_touch() {
        let save = MemoryRequest::Save {
            key: "editor".into(),
            value: "helix".into(),
        };
        let card = super::card(&ApprovalRequest::Memory((save).clone()), &canvas(80));
        assert_eq!(rows(&card.lines), ["  remember  editor = helix"]);
        assert_eq!(card.question, "Save this to memory?");

        let delete = MemoryRequest::Delete {
            key: "editor".into(),
        };
        let card = super::card(&ApprovalRequest::Memory((delete).clone()), &canvas(80));
        assert_eq!(rows(&card.lines), ["  forget  editor"]);
        assert_eq!(card.question, "Delete editor from memory?");

        let fetch = FetchRequest {
            url: "http://localhost:3000/health".into(),
            host: "localhost".into(),
        };
        let card = super::card(&ApprovalRequest::PrivateFetch((fetch).clone()), &canvas(80));
        assert_eq!(
            rows(&card.lines),
            [
                "  fetch  http://localhost:3000/health",
                "  host  localhost, a loopback, private or link-local address"
            ]
        );
        assert_eq!(card.question, "Fetch from localhost?");
    }

    #[test]
    fn an_explanation_adds_only_its_own_rows_under_the_card() {
        let assessment = Assessment {
            score: 6,
            summary: "deletes the build directory".into(),
            risks: vec!["cannot be undone".into(), "removes caches".into()],
        };
        let look = canvas(120).look;
        assert_eq!(
            rows(&advisory("rm -rf build", &assessment, &look)),
            [
                "  advisory  6/10 caution · deletes the build directory; risks: cannot be undone, \
              removes caches"
            ]
        );
        // A script of several lines is not repeated either.
        assert_eq!(advisory("cd build\nrm -rf *", &assessment, &look).len(), 1);
    }
}
