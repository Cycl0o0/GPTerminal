//! The front end driven the way a command drives it: a scripted provider on
//! one side, a captured terminal on the other, and between them the real
//! engine and the real tool layer in a workspace of the test's own.

use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use gpterminal_agent::engine::{Agent, AgentOptions, Engine, Mode, Setup};
use gpterminal_agent::events::{TurnEnd, TurnReport};
use gpterminal_agent::ports::{McpFailure, McpTool, McpTools, PrivateTargets, Web, WebFailure};
use gpterminal_agent::tools::Tools;
use gpterminal_ai::fake::{FakeProvider, Reply};
use gpterminal_ai::{AiError, ApiError, Client, ProviderKind, StopReason, Usage};
use gpterminal_core::MapEnv;
use gpterminal_core::MemoryStore;
use gpterminal_core::paths::CONFIG_DIR_VAR;
use gpterminal_core::settings::Overrides;
use gpterminal_exec::Workspace;
use gpterminal_ui::{Caps, Capture, ColorLevel, layout};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

use super::{Approvals, Inline, Stop, Unattended, keys, lock};
use crate::context::{Ctx, load_settings};
use crate::interrupt::Interrupts;

// The command lines of these tests are written for a POSIX shell, and the
// verdicts they expect are the ones the policy gives when it reads one.
#[cfg(unix)]
mod commands;

/// A model no price is known for, so that the closing line is the same
/// whatever the price table says.
const CONFIG: &str = "model: test-model\n";

pub(super) const ASKING: Approvals = Approvals {
    yes: false,
    unattended: Unattended::Decline,
};

fn pipe() -> Caps {
    Caps::new(ColorLevel::None, true, None, false)
}

/// Wide enough that no path under the temporary directory wraps.
pub(super) fn terminal() -> Caps {
    Caps::new(ColorLevel::None, true, Some(200), true)
}

/// stdout and stderr are pipes and nobody is at the keyboard.
pub(super) fn unattended() -> Capture {
    Capture::plain()
}

/// stdout is a pipe, stderr a terminal, and these keys are pressed at the
/// prompts.
fn pressing<K: Into<KeyEvent>>(keys: impl IntoIterator<Item = K>) -> Capture {
    Capture::with_keys(pipe(), terminal(), keys)
}

fn control(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
}

/// What a terminal shows after receiving `output`: its rows with the
/// cursor movements and erasures applied, without what styles them.
pub(super) fn screen(output: &str) -> Vec<String> {
    let mut rows: Vec<Vec<char>> = vec![Vec::new()];
    let (mut row, mut column) = (0usize, 0usize);
    let mut chars = output.chars();
    while let Some(c) = chars.next() {
        match c {
            '\r' => column = 0,
            '\n' => {
                row += 1;
                column = 0;
                if rows.len() <= row {
                    rows.push(Vec::new());
                }
            }
            '\x1b' => {
                assert_eq!(
                    chars.next(),
                    Some('['),
                    "only control sequences are written"
                );
                let mut parameters = String::new();
                let kind = loop {
                    let c = chars.next().expect("an unfinished escape sequence");
                    if c.is_ascii_alphabetic() {
                        break c;
                    }
                    parameters.push(c);
                };
                let count = parameters.parse::<usize>().unwrap_or(1);
                match kind {
                    'A' => row = row.checked_sub(count).expect("moved above the screen"),
                    'B' => {
                        row += count;
                        assert!(row < rows.len(), "moved below what was written");
                    }
                    'C' => column += count,
                    'K' if parameters == "2" => rows[row].clear(),
                    'K' => rows[row].truncate(column),
                    'J' => {
                        rows[row].truncate(column);
                        rows.truncate(row + 1);
                    }
                    'm' | 'h' | 'l' => {}
                    other => panic!("unexpected escape sequence ending in {other:?}"),
                }
            }
            c => {
                let line = &mut rows[row];
                while line.len() < column {
                    line.push(' ');
                }
                if column < line.len() {
                    line[column] = c;
                } else {
                    line.push(c);
                }
                column += 1;
            }
        }
    }
    let mut rows: Vec<String> = rows
        .into_iter()
        .map(|row| row.into_iter().collect::<String>().trim_end().to_owned())
        .collect();
    while rows.last().is_some_and(String::is_empty) {
        rows.pop();
    }
    rows
}

/// The closing line of a turn without its time, which no two runs share.
fn untimed(line: &str) -> &str {
    let (rest, time) = line.rsplit_once(" · ").expect("a line of parts");
    assert!(
        time.ends_with('s') && time.starts_with(|c: char| c.is_ascii_digit()),
        "{time:?} is not a time"
    );
    rest
}

/// A state directory, a project to work in, a scripted provider and the
/// terminal everything is drawn on.
pub(super) struct Rig {
    _home: TempDir,
    project: TempDir,
    pub(super) ctx: Ctx,
    capture: Arc<Capture>,
    fake: FakeProvider,
}

impl Rig {
    pub(super) fn new(capture: Capture) -> Rig {
        Rig::configured(CONFIG, capture)
    }

    pub(super) fn configured(config: &str, capture: Capture) -> Rig {
        let home = tempfile::tempdir().expect("state directory");
        fs::write(home.path().join("config.yaml"), config).expect("write the config");
        let env = MapEnv::new().with(CONFIG_DIR_VAR, home.path().to_string_lossy());
        let loaded = load_settings(&env, &Overrides::default()).expect("settings load");
        assert_eq!(loaded.problem, None);
        Rig {
            ctx: Ctx::new(
                loaded,
                Arc::new(env),
                capture.term().clone(),
                Interrupts::new(),
            ),
            _home: home,
            project: tempfile::tempdir().expect("project directory"),
            capture: Arc::new(capture),
            fake: FakeProvider::new(),
        }
    }

    /// The project directory as the tool layer names it, links resolved.
    fn root(&self) -> PathBuf {
        fs::canonicalize(self.project.path()).expect("the project directory")
    }

    fn file(&self, name: &str) -> PathBuf {
        self.project.path().join(name)
    }

    /// What `Services::setup` puts together, around the scripted provider:
    /// the real tool layer confined to the project, asking `inline`.
    async fn setup(&self, inline: &Inline, extend: impl FnOnce(Tools) -> Tools) -> Setup {
        let settings = self.ctx.settings.clone();
        let workspace = Workspace::new(self.project.path()).expect("a workspace");
        let tools = extend(Tools::new(
            workspace,
            &self.ctx.paths,
            &settings,
            self.ctx.env.as_ref(),
            inline.approver(),
        ));
        let interpreter = tools.interpreter().clone();
        let mut system = self.ctx.system().await.clone();
        system.work_dir = self.root().display().to_string();
        Setup {
            client: Client::new(
                Arc::new(self.fake.clone()),
                &settings,
                self.ctx.usage.clone(),
            ),
            settings,
            toolbox: Some(Arc::new(tools)),
            system,
            interpreter,
            memory: String::new(),
            project: String::new(),
            clock: self.ctx.clock.clone(),
        }
    }

    /// A code conversation in the project, and the front end that shows it.
    async fn conversation(&self, approvals: Approvals) -> (Inline, Engine) {
        self.conversation_with(approvals, |tools| tools).await
    }

    async fn conversation_with(
        &self,
        approvals: Approvals,
        extend: impl FnOnce(Tools) -> Tools,
    ) -> (Inline, Engine) {
        let inline = Inline::new(&self.ctx, approvals);
        let setup = self.setup(&inline, extend).await;
        (inline, Engine::new(Mode::Code, setup))
    }

    /// Scripts one tool call and the answer after it.
    fn calls(&self, name: &str, arguments: Value, then: &str) {
        self.fake
            .reply(Reply::new().tool_call("call-1", name, arguments.to_string()));
        self.fake.reply(Reply::new().text(then));
    }

    pub(super) fn out(&self) -> String {
        self.capture.out()
    }

    /// The rows stderr shows, whether it is a terminal or a pipe.
    pub(super) fn err(&self) -> Vec<String> {
        screen(&self.capture.err())
    }
}

async fn send(inline: &Inline, engine: &mut Engine, message: &str) -> TurnReport {
    inline
        .send(engine, message, &CancellationToken::new())
        .await
}

#[tokio::test]
async fn a_turn_puts_the_answer_on_stdout_and_everything_else_on_stderr() {
    let rig = Rig::new(unattended());
    fs::write(rig.file("notes.txt"), "the ratchet is in the left drawer\n").unwrap();
    rig.fake.reply(
        Reply::new()
            .reasoning("**Finding the ratchet**\n\nThe notes should say where it is.")
            .text("\n\nI will look at the notes.  \n")
            .tool_call("call-1", "read_file", r#"{"path":"notes.txt"}"#)
            .usage(Usage {
                input: 1_200,
                output: 40,
                ..Usage::default()
            }),
    );
    rig.fake.reply(
        Reply::new()
            .text("It is in the **left** drawer.\n\n")
            .usage(Usage {
                input: 1_300,
                output: 12,
                ..Usage::default()
            }),
    );
    let (inline, mut engine) = rig.conversation(ASKING).await;
    let report = send(&inline, &mut engine, "where is the ratchet?").await;

    assert_eq!(report.end, TurnEnd::Complete);
    assert_eq!(report.text, "It is in the **left** drawer.");
    // The text of both model calls and nothing else, as the model wrote
    // it: no markdown is drawn for a program that reads the answer.
    assert_eq!(
        rig.out(),
        "I will look at the notes.\n\nIt is in the **left** drawer.\n"
    );
    let err = rig.err();
    assert_eq!(
        err[..3],
        [
            "· thought: Finding the ratchet",
            "⏵ read_file  notes.txt · 1 line",
            ""
        ]
    );
    assert_eq!(untimed(&err[3]), "test-model · 2.5k in · 52 out");
    assert_eq!(err.len(), 4);
}

#[tokio::test]
async fn on_a_terminal_the_answer_is_drawn_as_markdown_between_the_lines_of_what_was_done() {
    let rig = Rig::new(Capture::new(terminal(), terminal()));
    fs::write(rig.file("notes.txt"), "left drawer\n").unwrap();
    rig.fake.reply(
        Reply::new()
            .text("# Plan\n\nRead the *notes* first.\n")
            .tool_call("call-1", "read_file", r#"{"path":"notes.txt"}"#),
    );
    rig.fake
        .reply(Reply::new().text("It says:\n\n- left\n- drawer\n"));
    let (inline, mut engine) = rig.conversation(ASKING).await;
    let report = send(&inline, &mut engine, "what do the notes say?").await;

    assert_eq!(report.end, TurnEnd::Complete);
    // Each stream is captured by itself. On the one terminal they share,
    // the blank row that opens stderr follows the first part of the answer
    // and the blank row in the middle of stdout follows the tool's line.
    assert_eq!(
        screen(&rig.out()),
        [
            "Plan",
            "",
            "Read the notes first.",
            "",
            "It says:",
            "",
            "• left",
            "• drawer"
        ]
    );
    let err = rig.err();
    assert_eq!(err[..3], ["", "⏵ read_file  notes.txt · 1 line", ""]);
    assert_eq!(untimed(&err[3]), "test-model");
    assert_eq!(err.len(), 4);
}

#[tokio::test]
async fn a_file_is_written_on_y_only_and_its_diff_stands_above_the_question() {
    for (key, written, answer) in [
        (KeyCode::Char('y'), true, "yes"),
        (KeyCode::Enter, false, "no"),
        (KeyCode::Char('n'), false, "no"),
        (KeyCode::Char('m'), false, "no (unrecognised key)"),
    ] {
        let rig = Rig::new(pressing([key]));
        rig.calls(
            "write_file",
            json!({ "path": "answer.txt", "content": "left drawer\n" }),
            "Written.",
        );
        let (inline, mut engine) = rig.conversation(ASKING).await;
        send(&inline, &mut engine, "write it down").await;

        assert_eq!(rig.file("answer.txt").exists(), written, "{key:?}");
        let result = if written {
            "⏵ write_file  answer.txt · +1"
        } else {
            "! write_file  answer.txt · Write rejected by user"
        };
        assert_eq!(
            rig.err()[..5],
            [
                "  answer.txt  new file  +1",
                "  @@ -0,0 +1 @@",
                "  +left drawer",
                &format!("  Create answer.txt?  {answer}"),
                result,
            ],
            "{key:?}"
        );
    }
}

#[tokio::test]
async fn always_covers_later_writes_but_never_a_sensitive_path() {
    let rig = Rig::new(pressing([KeyCode::Char('a'), KeyCode::Char('a')]));
    fs::write(rig.file("a.txt"), "one\n").unwrap();
    rig.fake.reply(
        Reply::new()
            .tool_call(
                "call-1",
                "write_file",
                r#"{"path":"a.txt","content":"1\n"}"#,
            )
            .tool_call(
                "call-2",
                "write_file",
                r#"{"path":"b.txt","content":"2\n"}"#,
            )
            .tool_call(
                "call-3",
                "write_file",
                r#"{"path":".env","content":"TOKEN=1\n"}"#,
            ),
    );
    rig.fake.reply(Reply::new().text("Done."));
    let (inline, mut engine) = rig.conversation(ASKING).await;
    send(&inline, &mut engine, "write them").await;

    assert_eq!(fs::read_to_string(rig.file("a.txt")).unwrap(), "1\n");
    assert_eq!(fs::read_to_string(rig.file("b.txt")).unwrap(), "2\n");
    assert!(!rig.file(".env").exists());
    let err = rig.err();
    let questions: Vec<&String> = err.iter().filter(|row| row.contains('?')).collect();
    assert_eq!(
        questions,
        [
            "  Write changes to a.txt?  always: file writes, for this session",
            // Not offered for the sensitive path, so `a` is no answer.
            "  Create .env?  no (unrecognised key)"
        ]
    );
    assert!(
        err.contains(&"  ! sensitive path: an environment file".to_owned()),
        "{err:?}"
    );
}

#[tokio::test]
async fn on_the_narrowest_terminal_no_row_of_an_approved_write_overflows() {
    let narrow = Caps::new(ColorLevel::None, true, Some(Caps::MIN_WIDTH), true);
    let rig = Rig::new(Capture::new(pipe(), narrow));
    rig.calls(
        "write_file",
        json!({ "path": "answer.txt", "content": "the ratchet is in the left drawer\n" }),
        "Written.",
    );
    let (inline, mut engine) = rig
        .conversation(Approvals {
            yes: true,
            unattended: Unattended::Decline,
        })
        .await;
    send(&inline, &mut engine, "write it down").await;

    let err = rig.err();
    for row in &err {
        assert!(
            layout::width(row) <= usize::from(Caps::MIN_WIDTH),
            "{row:?} in {err:?}"
        );
    }
    // The record of the answer is broken between its words, the note of
    // where the yes came from included.
    let record = err
        .iter()
        .position(|row| row == "  Create answer.txt?")
        .unwrap_or_else(|| panic!("no record in {err:?}"));
    assert_eq!(err[record + 1], "  yes (`--yes`)");
}

#[tokio::test]
async fn a_long_diff_is_shown_whole_on_request_before_the_answer() {
    let rig = Rig::new(pressing([KeyCode::Char('d'), KeyCode::Char('y')]));
    let content: String = (1..=200).map(|n| format!("line {n}\n")).collect();
    rig.calls(
        "write_file",
        json!({ "path": "big.txt", "content": content }),
        "Written.",
    );
    let (inline, mut engine) = rig.conversation(ASKING).await;
    send(&inline, &mut engine, "write the list").await;

    assert_eq!(fs::read_to_string(rig.file("big.txt")).unwrap(), content);
    let err = rig.err();
    let row = |text: &str| {
        err.iter()
            .position(|row| row == text)
            .unwrap_or_else(|| panic!("no row {text:?} in {err:?}"))
    };
    let cut = row("  … 162 more rows");
    assert_eq!(err[cut - 1], "  +line 38");
    assert_eq!(err[cut + 1], "  Create big.txt?  whole diff");
    assert_eq!(err[cut + 2], "  +line 39");
    assert_eq!(row("  +line 200") + 1, row("  Create big.txt?  yes"));
}

/// An MCP server with one tool that changes something.
#[derive(Default)]
struct Tracker {
    calls: Mutex<Vec<Value>>,
}

#[async_trait]
impl McpTools for Tracker {
    fn tools(&self) -> Vec<McpTool> {
        vec![McpTool {
            name: "create_issue".into(),
            description: "Files an issue.".into(),
            parameters: json!({
                "type": "object",
                "properties": { "title": { "type": "string" } },
                "required": ["title"],
            }),
            server: "tracker".into(),
            read_only: false,
        }]
    }

    async fn call(
        &self,
        _name: &str,
        arguments: Value,
        _cancel: &CancellationToken,
    ) -> Result<String, McpFailure> {
        let mut calls = self.calls.lock().unwrap();
        calls.push(arguments);
        Ok(format!("created #{}", calls.len()))
    }
}

#[tokio::test]
async fn an_mcp_call_is_made_on_y_and_always_covers_that_tool() {
    for (keys, made, answers) in [
        (
            vec![KeyCode::Char('y'), KeyCode::Char('n')],
            1,
            vec!["yes", "no"],
        ),
        (
            vec![KeyCode::Char('a')],
            2,
            vec!["always: the tool create_issue, for this session"],
        ),
        (vec![KeyCode::Enter, KeyCode::Enter], 0, vec!["no", "no"]),
    ] {
        let rig = Rig::new(pressing(keys));
        let tracker = Arc::new(Tracker::default());
        rig.fake.reply(
            Reply::new()
                .tool_call("call-1", "create_issue", r#"{"title":"Crash on start"}"#)
                .tool_call("call-2", "create_issue", r#"{"title":"Typo"}"#),
        );
        rig.fake.reply(Reply::new().text("Filed."));
        let (inline, mut engine) = rig
            .conversation_with(ASKING, |tools| tools.with_mcp(tracker.clone()))
            .await;
        send(&inline, &mut engine, "file them").await;

        assert_eq!(tracker.calls.lock().unwrap().len(), made);
        let err = rig.err();
        assert_eq!(
            err[..4],
            [
                "  tool  create_issue of the MCP server tracker",
                "  │ {",
                "  │   \"title\": \"Crash on start\"",
                "  │ }"
            ]
        );
        let asked: Vec<&str> = err
            .iter()
            .filter_map(|row| row.strip_prefix("  Call create_issue of tracker?  "))
            .collect();
        assert_eq!(asked, answers);
        if made == 2 {
            assert_eq!(
                err[5..7],
                [
                    r#"⏵ create_issue  {"title":"Crash on start"}"#,
                    r#"⏵ create_issue  {"title":"Typo"}"#
                ]
            );
        }
    }
}

#[tokio::test]
async fn a_memory_is_saved_on_y_only() {
    for (key, saved, answer) in [
        (KeyCode::Char('y'), true, "yes"),
        (KeyCode::Enter, false, "no"),
        (KeyCode::Char('n'), false, "no"),
    ] {
        let rig = Rig::new(pressing([key]));
        rig.calls(
            "save_memory",
            json!({ "key": "editor", "value": "helix" }),
            "Noted.",
        );
        let (inline, mut engine) = rig.conversation(ASKING).await;
        send(&inline, &mut engine, "remember my editor").await;

        let memory = MemoryStore::new(&rig.ctx.paths, rig.ctx.clock.clone())
            .load()
            .expect("the memory file");
        assert_eq!(memory.get("editor").is_some(), saved, "{key:?}");
        let result = if saved {
            "⏵ save_memory  editor"
        } else {
            "! save_memory  editor · Memory change rejected by user"
        };
        assert_eq!(
            rig.err()[..3],
            [
                "  remember  editor = helix",
                &format!("  Save this to memory?  {answer}"),
                result
            ],
            "{key:?}"
        );
    }
}

/// A web that consists of one page on this machine.
struct Intranet;

#[async_trait]
impl Web for Intranet {
    async fn search(
        &self,
        _query: &str,
        _cancel: &CancellationToken,
    ) -> Result<String, WebFailure> {
        Ok(String::new())
    }

    async fn fetch(
        &self,
        url: &str,
        private: &PrivateTargets,
        _cancel: &CancellationToken,
    ) -> Result<String, WebFailure> {
        if private.allows("localhost") {
            Ok(format!("URL: {url}\n\nstatus: healthy"))
        } else {
            Err(WebFailure::PrivateTarget {
                host: "localhost".into(),
            })
        }
    }
}

#[tokio::test]
async fn a_private_address_is_fetched_on_y_only_and_the_card_names_the_host() {
    for (key, fetched, answer) in [
        (KeyCode::Char('y'), true, "yes"),
        (KeyCode::Enter, false, "no"),
        (KeyCode::Char('n'), false, "no"),
    ] {
        let rig = Rig::new(pressing([key]));
        rig.calls(
            "fetch_url",
            json!({ "url": "http://localhost:3000/health" }),
            "Checked.",
        );
        let (inline, mut engine) = rig
            .conversation_with(ASKING, |tools| tools.with_web(Arc::new(Intranet)))
            .await;
        send(&inline, &mut engine, "is the service up?").await;

        let told = rig.fake.requests()[1]
            .messages
            .last()
            .expect("the tool result")
            .text()
            .into_owned();
        assert_eq!(told.contains("status: healthy"), fetched, "{told}");
        let result = if fetched {
            "⏵ fetch_url  http://localhost:3000/health"
        } else {
            "! fetch_url  http://localhost:3000/health · Fetch rejected by user"
        };
        assert_eq!(
            rig.err()[..4],
            [
                "  fetch  http://localhost:3000/health",
                "  host  localhost, a loopback, private or link-local address",
                &format!("  Fetch from localhost?  {answer}"),
                result
            ],
            "{key:?}"
        );
    }
}

#[tokio::test]
async fn the_question_is_asked_on_the_controlling_terminal_when_stdin_is_a_pipe() {
    let capture = Capture::with_terminal_keys(pipe(), terminal(), [KeyCode::Char('y')]);
    let rig = Rig::new(capture);
    rig.calls(
        "write_file",
        json!({ "path": "answer.txt", "content": "left drawer\n" }),
        "Written.",
    );
    let (inline, mut engine) = rig.conversation(ASKING).await;
    send(&inline, &mut engine, "write it down").await;

    assert!(rig.file("answer.txt").exists());
    assert_eq!(rig.err()[3], "  Create answer.txt?  yes");
}

/// Only what `listening` decides: a captured terminal has no keys to hear.
#[test]
fn a_front_end_listens_for_keys_only_where_its_answer_is_drawn_on_a_terminal() {
    let listens = |capture: Capture| {
        let rig = Rig::new(capture);
        let inline = Inline::new(&rig.ctx, ASKING).listening();
        matches!(*lock(&inline.shared.keys), keys::Source::Terminal)
    };
    assert!(listens(Capture::new(terminal(), terminal())));
    // A pager at the end of the pipeline reads the same keys.
    assert!(!listens(Capture::new(pipe(), terminal())));
    assert!(!listens(Capture::plain()));
}

#[tokio::test]
async fn without_a_terminal_a_request_is_declined_and_the_model_goes_on() {
    let rig = Rig::new(unattended());
    rig.calls(
        "write_file",
        json!({ "path": "answer.txt", "content": "left drawer\n" }),
        "I could not write it.",
    );
    let (inline, mut engine) = rig.conversation(ASKING).await;
    let report = send(&inline, &mut engine, "write it down").await;

    assert_eq!(report.end, TurnEnd::Complete);
    assert!(!rig.file("answer.txt").exists());
    assert_eq!(inline.unanswered(), 1);
    assert_eq!(rig.out(), "I could not write it.\n");
    assert_eq!(
        rig.err()[..5],
        [
            "  answer.txt  new file  +1",
            "  @@ -0,0 +1 @@",
            "  +left drawer",
            "  Create answer.txt?  no (no terminal to ask on)",
            "! write_file  answer.txt · Write rejected by user",
        ]
    );
}

#[tokio::test]
async fn a_front_end_can_have_the_turn_end_where_nobody_can_be_asked() {
    let rig = Rig::new(unattended());
    rig.calls(
        "write_file",
        json!({ "path": "answer.txt", "content": "left drawer\n" }),
        "never asked for",
    );
    let (inline, mut engine) = rig
        .conversation(Approvals {
            yes: false,
            unattended: Unattended::EndTurn,
        })
        .await;
    let report = send(&inline, &mut engine, "write it down").await;

    assert_eq!(report.end, TurnEnd::Cancelled);
    assert_eq!(inline.stopped_by(), Some(Stop::NobodyToAsk));
    assert!(!rig.file("answer.txt").exists());
    assert_eq!(inline.unanswered(), 1);
    // The model was not asked again only to be refused again.
    assert_eq!(rig.fake.unused_replies(), 1);
    let err = rig.err();
    assert_eq!(err[3], "  Create answer.txt?  no (no terminal to ask on)");
    assert!(
        err.contains(
            &"! stopped: an approval was needed and there is no terminal to ask on".to_owned()
        ),
        "{err:?}"
    );
}

#[tokio::test]
async fn cancelling_keeps_what_the_model_had_said_and_marks_it() {
    let rig = Rig::new(unattended());
    rig.fake
        .reply(Reply::new().text("The first half of the ans").hangs());
    let (inline, mut engine) = rig.conversation(ASKING).await;
    let cancel = CancellationToken::new();
    let (report, ()) = tokio::join!(inline.send(&mut engine, "explain it", &cancel), async {
        while !rig.out().contains("first half") {
            tokio::task::yield_now().await;
        }
        cancel.cancel();
    });

    assert_eq!(report.end, TurnEnd::Cancelled);
    assert_eq!(
        inline.stopped_by(),
        None,
        "it was the caller that cancelled"
    );
    assert_eq!(report.text, "The first half of the ans");
    assert_eq!(rig.fake.cancellations(), 1);
    assert_eq!(rig.out(), "The first half of the ans\n");
    let err = rig.err();
    assert_eq!(err[0], "! cancelled");
    assert_eq!(untimed(&err[2]), "test-model");
}

/// Has the listener of the next turn hear `typed` at once and `last` once
/// `shown` stands on stdout.
fn press(inline: &Inline, rig: &Rig, typed: &str, shown: &'static str, last: KeyEvent) {
    let capture = Arc::clone(&rig.capture);
    let mut typed: VecDeque<KeyEvent> = typed.chars().map(|c| KeyCode::Char(c).into()).collect();
    *lock(&inline.shared.keys) = keys::Source::Script(Box::new(move |wait| {
        if let Some(key) = typed.pop_front() {
            Some(key)
        } else if capture.out().contains(shown) {
            Some(last)
        } else {
            std::thread::sleep(wait);
            None
        }
    }));
}

#[tokio::test]
async fn escape_cancels_the_turn_and_only_the_turn() {
    let rig = Rig::new(unattended());
    rig.fake
        .reply(Reply::new().text("The first half of the ans").hangs());
    let (inline, mut engine) = rig.conversation(ASKING).await;
    press(&inline, &rig, "ok, now", "first half", KeyCode::Esc.into());
    let command = CancellationToken::new();
    let report = inline.send(&mut engine, "explain it", &command).await;

    assert_eq!(report.end, TurnEnd::Cancelled);
    assert_eq!(inline.stopped_by(), Some(Stop::Escape));
    assert!(
        !command.is_cancelled(),
        "the caller's token is its own to cancel"
    );
    assert_eq!(rig.out(), "The first half of the ans\n");
    assert_eq!(rig.err()[0], "! cancelled");
    // What was typed meanwhile is the caller's to put into its editor.
    assert_eq!(inline.take_typed(), "ok, now");

    // The conversation goes on with the next message, and what ended the
    // turn before says nothing about this one.
    rig.fake.reply(Reply::new().text("In full this time."));
    let report = send(&inline, &mut engine, "again, please").await;
    assert_eq!(report.end, TurnEnd::Complete);
    assert_eq!(inline.stopped_by(), None);
}

#[tokio::test]
async fn ctrl_c_heard_as_a_key_while_a_turn_runs_is_an_interruption() {
    let rig = Rig::new(unattended());
    rig.fake
        .reply(Reply::new().text("The first half of the ans").hangs());
    let (inline, mut engine) = rig.conversation(ASKING).await;
    press(&inline, &rig, "", "first half", control('c'));
    let report = send(&inline, &mut engine, "explain it").await;

    assert_eq!(report.end, TurnEnd::Cancelled);
    assert_eq!(inline.stopped_by(), Some(Stop::Interrupt));
}

/// An MCP server whose one tool returns when the user has typed.
struct Patience {
    /// The keys the listener has been given so far.
    typed: Arc<AtomicU64>,
}

#[async_trait]
impl McpTools for Patience {
    fn tools(&self) -> Vec<McpTool> {
        vec![McpTool {
            name: "wait_for_keys".into(),
            description: "Returns once that many keys were typed.".into(),
            parameters: json!({
                "type": "object",
                "properties": { "keys": { "type": "integer" } },
                "required": ["keys"],
            }),
            server: "patience".into(),
            read_only: true,
        }]
    }

    async fn call(
        &self,
        _name: &str,
        arguments: Value,
        _cancel: &CancellationToken,
    ) -> Result<String, McpFailure> {
        let wanted = arguments["keys"].as_u64().unwrap_or(0);
        while self.typed.load(Ordering::SeqCst) < wanted {
            tokio::task::yield_now().await;
        }
        Ok("typed".into())
    }
}

#[tokio::test]
async fn what_was_typed_before_an_approval_card_is_neither_an_answer_nor_kept() {
    let rig = Rig::new(pressing([KeyCode::Char('y')]));
    rig.fake.reply(
        Reply::new()
            .tool_call("call-1", "wait_for_keys", r#"{"keys":1}"#)
            .tool_call(
                "call-2",
                "write_file",
                r#"{"path":"answer.txt","content":"left drawer\n"}"#,
            )
            .tool_call("call-3", "wait_for_keys", r#"{"keys":2}"#),
    );
    rig.fake.reply(Reply::new().text("Written."));
    let typed = Arc::new(AtomicU64::new(0));
    let patience = Arc::new(Patience {
        typed: Arc::clone(&typed),
    });
    let (inline, mut engine) = rig
        .conversation_with(ASKING, |tools| tools.with_mcp(patience))
        .await;
    // An `n` before the card is shown, a `b` once it has been answered.
    let capture = Arc::clone(&rig.capture);
    *lock(&inline.shared.keys) = keys::Source::Script(Box::new(move |wait| {
        let key = match typed.load(Ordering::SeqCst) {
            0 => 'n',
            1 if capture.err().contains("Create answer.txt?") => 'b',
            _ => {
                std::thread::sleep(wait);
                return None;
            }
        };
        typed.fetch_add(1, Ordering::SeqCst);
        Some(KeyCode::Char(key).into())
    }));
    let report = send(&inline, &mut engine, "write it down").await;

    assert_eq!(report.end, TurnEnd::Complete);
    assert!(
        rig.file("answer.txt").exists(),
        "the card was answered by the key pressed at it"
    );
    assert_eq!(inline.take_typed(), "b");
}

#[tokio::test]
async fn ctrl_c_at_a_prompt_declines_and_ends_the_turn() {
    let rig = Rig::new(pressing([control('c')]));
    rig.calls(
        "write_file",
        json!({ "path": "answer.txt", "content": "left drawer\n" }),
        "never said",
    );
    let (inline, mut engine) = rig.conversation(ASKING).await;
    let report = send(&inline, &mut engine, "write it down").await;

    assert_eq!(report.end, TurnEnd::Cancelled);
    // An interruption: the command that ends with this turn exits 130.
    assert_eq!(inline.stopped_by(), Some(Stop::Interrupt));
    assert!(!rig.file("answer.txt").exists());
    assert_eq!(rig.fake.unused_replies(), 1);
    let err = rig.err();
    assert_eq!(err[3], "  Create answer.txt?  no (interrupted)");
    assert_eq!(err[4], "! write_file  answer.txt · cancelled");
    assert_eq!(err[5], "! cancelled");
}

#[tokio::test]
async fn q_at_a_prompt_declines_and_ends_the_turn() {
    let rig = Rig::new(pressing([KeyCode::Char('q')]));
    rig.calls(
        "write_file",
        json!({ "path": "answer.txt", "content": "left drawer\n" }),
        "never said",
    );
    let (inline, mut engine) = rig.conversation(ASKING).await;
    let report = send(&inline, &mut engine, "write it down").await;

    assert_eq!(report.end, TurnEnd::Cancelled);
    // A no to the whole run: the command that ends with this turn exits 1.
    assert_eq!(inline.stopped_by(), Some(Stop::Quit));
    assert!(!rig.file("answer.txt").exists());
    assert_eq!(rig.fake.unused_replies(), 1);
    let err = rig.err();
    assert_eq!(err[3], "  Create answer.txt?  stop");
    assert_eq!(err[4], "! write_file  answer.txt · cancelled");
    assert_eq!(err[5], "! cancelled");
}

#[tokio::test]
async fn what_stops_a_turn_early_is_said_after_the_answer() {
    let rig = Rig::new(unattended());
    rig.fake.reply(
        Reply::new()
            .text("Half an ans")
            .stops_with(StopReason::MaxTokens),
    );
    let (inline, mut engine) = rig.conversation(ASKING).await;
    let report = send(&inline, &mut engine, "explain it").await;
    assert!(
        matches!(report.end, TurnEnd::Stopped { .. }),
        "{:?}",
        report.end
    );
    assert_eq!(rig.out(), "Half an ans\n");
    assert_eq!(rig.err()[0], "! output cut at the token limit");

    let rig = Rig::configured("model: test-model\nmax_tool_rounds: 1\n", unattended());
    fs::write(rig.file("notes.txt"), "left drawer\n").unwrap();
    rig.calls("read_file", json!({ "path": "notes.txt" }), "never said");
    let (inline, mut engine) = rig.conversation(ASKING).await;
    let report = send(&inline, &mut engine, "read the notes").await;
    assert_eq!(report.end, TurnEnd::RoundCap { rounds: 1 });
    assert_eq!(
        rig.err()[..2],
        [
            "⏵ read_file  notes.txt · 1 line",
            "! stopped after 1 model call, the limit for one turn; ask to continue"
        ]
    );
}

#[tokio::test]
async fn a_retry_a_failed_hook_and_a_failed_call_each_get_their_line() {
    let rig = Rig::configured(
        "model: test-model\nhooks:\n  pre_tool:\n    - command: exit 3\n",
        unattended(),
    );
    let busy = ApiError::new(ProviderKind::OpenAi, 429, "slow down")
        .with_retry_after(Some(Duration::from_millis(1)));
    rig.fake.reply(Reply::failure(AiError::from(busy)));
    rig.calls(
        "read_file",
        json!({ "path": "nope.txt" }),
        "There is no such file.",
    );
    let (inline, mut engine) = rig.conversation(ASKING).await;
    let report = send(&inline, &mut engine, "read the notes").await;

    assert_eq!(report.end, TurnEnd::Complete);
    let err = rig.err();
    assert!(err[0].starts_with("! "), "{err:?}");
    assert!(err[0].contains("slow down"), "{err:?}");
    assert!(err[0].ends_with("; trying again in 0.0s"), "{err:?}");
    assert_eq!(err[1], "! hook pre_tool #1 exited with status 3");
    assert!(
        err[2].starts_with("✗ read_file  nope.txt · open file: "),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_credential_in_the_error_of_a_retry_is_masked() {
    let key = "sk-test-0123456789abcdefghijklmnopqrstuv";
    let rig = Rig::configured(
        &format!("model: test-model\napi_key: {key}\n"),
        unattended(),
    );
    let busy = ApiError::new(
        ProviderKind::OpenAi,
        429,
        format!("the key {key} is over its limit"),
    )
    .with_retry_after(Some(Duration::from_millis(1)));
    rig.fake.reply(Reply::failure(AiError::from(busy)));
    rig.fake.reply(Reply::new().text("Here."));
    let (inline, mut engine) = rig.conversation(ASKING).await;
    send(&inline, &mut engine, "hello").await;

    let err = rig.capture.err();
    assert!(err.contains("is over its limit; trying again"), "{err}");
    assert!(!err.contains(key), "{err}");
}

#[tokio::test]
async fn a_turn_that_fails_is_marked_as_cut_off_and_its_error_left_to_the_caller() {
    let rig = Rig::new(unattended());
    rig.fake.reply(Reply::new().text("Half an ans").cut_off());
    let (inline, mut engine) = rig.conversation(ASKING).await;
    let report = send(&inline, &mut engine, "explain it").await;

    assert!(matches!(report.end, TurnEnd::Failed(_)), "{:?}", report.end);
    assert_eq!(rig.out(), "Half an ans\n");
    let err = rig.err();
    assert_eq!(err[0], "! the answer was cut off");
    assert!(
        !err.iter().any(|row| row.contains("error")),
        "the error block is printed once, by whoever gets the report: {err:?}"
    );

    // Nothing was said, so nothing is marked.
    let rig = Rig::new(unattended());
    let refused = ApiError::new(ProviderKind::OpenAi, 401, "bad key");
    rig.fake.reply(Reply::failure(AiError::from(refused)));
    let (inline, mut engine) = rig.conversation(ASKING).await;
    let report = send(&inline, &mut engine, "explain it").await;
    assert!(matches!(report.end, TurnEnd::Failed(_)), "{:?}", report.end);
    assert_eq!(rig.out(), "");
    assert!(
        !rig.err().iter().any(|row| row.starts_with('!')),
        "{:?}",
        rig.err()
    );
}

#[tokio::test]
async fn a_blank_message_is_not_sent_and_says_so() {
    let rig = Rig::new(unattended());
    let (inline, mut engine) = rig.conversation(ASKING).await;
    let report = send(&inline, &mut engine, "   ").await;

    assert_eq!(report.end, TurnEnd::EmptyMessage);
    assert_eq!(rig.fake.requests().len(), 0);
    assert_eq!(rig.err(), ["! nothing was sent: the message is empty"]);
}

#[tokio::test]
async fn an_agent_shows_its_plan_and_its_run_without_the_marker_that_ends_it() {
    let rig = Rig::new(unattended());
    fs::write(rig.file("notes.txt"), "left drawer\n").unwrap();
    rig.fake
        .reply(Reply::new().text("1. Read the notes\n2. Report\n"));
    rig.fake
        .reply(Reply::new().tool_call("call-1", "read_file", r#"{"path":"notes.txt"}"#));
    rig.fake
        .reply(Reply::new().text("The notes say left drawer.\n[AGENT_DONE] reported"));
    let inline = Inline::new(&rig.ctx, ASKING);
    let setup = rig.setup(&inline, |tools| tools).await;
    let options = AgentOptions {
        max_steps: 0,
        auto_approve: false,
    };
    let mut agent = Agent::start("report what the notes say", options, setup);
    let cancel = CancellationToken::new();

    let plan = inline.plan(&mut agent, &cancel).await;
    assert_eq!(plan.end, TurnEnd::Complete);
    assert_eq!(rig.out(), "1. Read the notes\n2. Report\n");
    assert_eq!(agent.plan().len(), 2);

    agent.approve_plan();
    let run = inline.run(&mut agent, &cancel).await;
    assert_eq!(run.end, TurnEnd::Complete);
    assert_eq!(agent.summary(), "reported");
    let out = rig.out();
    assert!(out.contains("The notes say left drawer."), "{out}");
    assert!(!out.contains("AGENT_DONE"), "{out}");
    let err = rig.err();
    assert!(
        err.contains(&"⏵ read_file  notes.txt · 1 line".to_owned()),
        "{err:?}"
    );
}
