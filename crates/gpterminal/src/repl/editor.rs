//! The line editor at the REPL's prompt: reedline, with the input history
//! of the conversation's kind, completion of slash commands and of the
//! paths `/add` takes, and the keys of the full-screen UI (Enter sends, Alt+Enter
//! and Ctrl+J start a new line, Ctrl+D on an empty line quits, Ctrl+S saves
//! the conversation and Ctrl+N starts a new one).
//!
//! The editor draws on standard error, like every prompt of the program,
//! so the answers on standard output stay a clean record.

use std::borrow::Cow;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use crossterm::execute;
use gpterminal_agent::slash::CATALOG;
use gpterminal_core::settings::{ApprovalMode, Effort};
use gpterminal_tui::slash::history;
use gpterminal_ui::components::Look;
use gpterminal_ui::{Caps, Role, Term, Theme, ansi, layout};
use ratatui::text::{Line, Span};
use reedline::{
    Completer, CompletionResult, EditCommand, KeyCode, KeyModifiers, Keybindings, Prompt,
    PromptEditMode, PromptHistorySearch, PromptHistorySearchStatus, Reedline, ReedlineEvent,
    Signal, Suggestion, ValidationResult, Validator,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::history::InputHistory;
use super::lines::{Lines, Read};
use crate::line_editor;

/// How long the editor is given to notice that the command is stopping and
/// to put the terminal back itself.
const LETTING_GO: Duration = Duration::from_secs(2);

/// The keys that stand for a slash command, as in the full-screen UI. The
/// command is carried out as if typed, with what is being typed left in
/// the editor for afterwards.
const SHORTCUTS: [(char, &str); 2] = [('s', "/save"), ('n', "/clear")];

/// Lines typed at the terminal.
pub(crate) struct Terminal {
    term: Term,
    asks: std::sync::mpsc::Sender<String>,
    answers: mpsc::UnboundedReceiver<Heard>,
    /// Set to end a read the editor is in.
    give_up: Arc<AtomicBool>,
    stop: CancellationToken,
    history: InputHistory,
}

/// What one read of the editor came to.
#[derive(Debug, PartialEq, Eq)]
enum Heard {
    /// What was submitted, or how the read ended.
    Typed(Read),
    /// The command of one of the [`SHORTCUTS`]: carried out, and not kept
    /// for recall as if it had been typed.
    Shortcut(String),
}

impl Terminal {
    /// `mode` names the conversation at the prompt (`chat ❯`); `history`
    /// is the file of what was typed at it; `work_dir` is where `/add`
    /// completes paths from. A stopped command ends the read it is in.
    pub(crate) fn open(
        term: &Term,
        mode: &str,
        history: &Path,
        work_dir: &Path,
        stop: CancellationToken,
    ) -> io::Result<Terminal> {
        let history = InputHistory::load(history);
        let err = term.err();
        let prompt = ReplPrompt::new(mode, &err.look(), &err.caps());
        let give_up = Arc::new(AtomicBool::new(false));
        let (asks, asked) = std::sync::mpsc::channel::<String>();
        let (answers, answered) = mpsc::unbounded_channel();
        let recalled = history.entries().to_vec();
        let theme = err.theme();
        let completer = Completions {
            work_dir: work_dir.to_path_buf(),
        };
        let signal = Arc::clone(&give_up);
        // The editor is not `Send`: it lives on a thread of its own, which
        // reads one line per request and ends when the source is dropped.
        std::thread::Builder::new()
            .name("repl-prompt".to_owned())
            .spawn(move || {
                let mut editor = editor(theme, completer, &recalled, signal);
                for typed in asked {
                    if !typed.is_empty() {
                        editor.run_edit_commands(&[EditCommand::InsertString(typed)]);
                    }
                    let heard = loop {
                        if let Some(heard) = heard(editor.read_line(&prompt)) {
                            break heard;
                        }
                    };
                    if let Heard::Shortcut(_) = heard {
                        // The editor leaves the cursor in the line it keeps;
                        // what the command says starts below it.
                        let _ = execute!(io::stderr(), crossterm::style::Print("\r\n"));
                    }
                    if answers.send(heard).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Terminal {
            term: term.clone(),
            asks,
            answers: answered,
            give_up,
            stop,
            history,
        })
    }
}

/// What a read of the editor ended with comes to; `None` when the editor
/// is to read on.
fn heard(signal: io::Result<Signal>) -> Option<Heard> {
    match signal {
        Ok(Signal::Success(text)) => Some(Heard::Typed(Read::Line(joined(&text)))),
        // Ctrl-C on a line with text in it clears the line.
        Ok(Signal::CtrlC(typed)) if !typed.is_empty() => None,
        Ok(Signal::CtrlC(_)) => Some(Heard::Typed(Read::Interrupted)),
        Ok(Signal::HostCommand(command)) => Some(Heard::Shortcut(command)),
        Ok(Signal::CtrlD | Signal::ExternalBreak(_)) | Err(_) => Some(Heard::Typed(Read::End)),
        Ok(_) => None,
    }
}

#[async_trait]
impl Lines for Terminal {
    async fn next(&mut self, typed: String) -> Read {
        if self.asks.send(typed).is_err() {
            return Read::End;
        }
        let heard = tokio::select! {
            heard = self.answers.recv() => heard.unwrap_or(Heard::Typed(Read::End)),
            () = self.stop.cancelled() => {
                self.give_up.store(true, Ordering::SeqCst);
                // The editor leaves its raw mode itself when it notices; a
                // terminal it did not give back is put back here.
                match tokio::time::timeout(LETTING_GO, self.answers.recv()).await {
                    Ok(_) => {}
                    Err(_) => line_editor::release_terminal(),
                }
                let _ = execute!(io::stderr(), crossterm::style::Print("\r\n"));
                Heard::Typed(Read::End)
            }
        };
        match heard {
            Heard::Typed(read) => {
                if let Read::Line(line) = &read {
                    self.history.remember(line, &self.term);
                }
                read
            }
            Heard::Shortcut(command) => Read::Line(command),
        }
    }
}

/// The submitted text with each line continued by a final `\` joined to the
/// next, the backslash dropped, as 3.x's prompt read it.
fn joined(text: &str) -> String {
    text.replace("\\\r\n", "\n").replace("\\\n", "\n")
}

fn editor(
    theme: Theme,
    completer: Completions,
    recalled: &[String],
    give_up: Arc<AtomicBool>,
) -> Reedline {
    line_editor::editor(
        theme,
        Box::new(completer),
        keybindings(),
        recalled,
        history::LIMIT,
    )
    .with_validator(Box::new(Continued))
    .with_break_signal(give_up)
}

/// Emacs keys, with Tab for completion and the keys of the full-screen UI.
/// Ctrl+N
/// no longer recalls the next line; Down does.
fn keybindings() -> Keybindings {
    let mut keys = line_editor::keybindings();
    for (modifiers, key) in [
        (KeyModifiers::ALT, KeyCode::Enter),
        (KeyModifiers::CONTROL, KeyCode::Char('j')),
    ] {
        keys.add_binding(
            modifiers,
            key,
            ReedlineEvent::Edit(vec![EditCommand::InsertNewline]),
        );
    }
    for (key, command) in SHORTCUTS {
        keys.add_binding(
            KeyModifiers::CONTROL,
            KeyCode::Char(key),
            ReedlineEvent::ExecuteHostCommand(command.to_owned()),
        );
    }
    keys
}

/// A line that ends in `\` goes on in the next one.
struct Continued;

impl Validator for Continued {
    fn validate(&self, line: &str) -> ValidationResult {
        if line.ends_with('\\') {
            ValidationResult::Incomplete
        } else {
            ValidationResult::Complete
        }
    }
}

/// `chat ❯ `, styled already: the editor must not colour it again.
struct ReplPrompt {
    left: String,
    /// As wide as the prompt, so that continued lines line up under it.
    continued: String,
}

impl ReplPrompt {
    fn new(mode: &str, look: &Look, caps: &Caps) -> ReplPrompt {
        let line = Line::from(vec![
            Span::styled(format!("{mode} "), look.style(Role::Dim)),
            Span::styled(look.glyphs.prompt, look.style(Role::Accent)),
            Span::raw(" "),
        ]);
        let line = layout::clean(&line);
        ReplPrompt {
            continued: " ".repeat(layout::line_width(&line)),
            left: ansi::line_to_ansi(&line, caps),
        }
    }
}

impl Prompt for ReplPrompt {
    fn render_prompt_left(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.left)
    }

    fn render_prompt_right(&self) -> Cow<'_, str> {
        Cow::Borrowed("")
    }

    fn render_prompt_indicator(&self, _mode: PromptEditMode) -> Cow<'_, str> {
        Cow::Borrowed("")
    }

    fn render_prompt_multiline_indicator(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.continued)
    }

    fn render_prompt_history_search_indicator(&self, search: PromptHistorySearch) -> Cow<'_, str> {
        Cow::Owned(match search.status {
            PromptHistorySearchStatus::Passing => format!("(history search: {}) ", search.term),
            PromptHistorySearchStatus::Failing => format!("(no match: {}) ", search.term),
        })
    }

    fn get_prompt_color(&self) -> reedline::Color {
        reedline::Color::Default
    }

    fn get_indicator_color(&self) -> reedline::Color {
        reedline::Color::Default
    }

    fn get_prompt_multiline_color(&self) -> reedline::Color {
        reedline::Color::Default
    }
}

/// Completes what can be completed at the prompt: the name of a slash
/// command, the level `/effort` and the mode `/approval` take, and the
/// path `/add` takes.
struct Completions {
    work_dir: PathBuf,
}

impl Completer for Completions {
    fn complete(&mut self, line: &str, pos: usize) -> CompletionResult {
        CompletionResult::fresh(completions(&self.work_dir, line, pos))
    }
}

fn completions(work_dir: &Path, line: &str, pos: usize) -> Vec<Suggestion> {
    let Some(before) = line.get(..pos) else {
        return Vec::new();
    };
    let Some(typed) = before.strip_prefix('/') else {
        return Vec::new();
    };
    let suggestion =
        |value: String, start: usize, description: Option<&str>, last: bool| Suggestion {
            value,
            description: description.map(str::to_owned),
            span: reedline::Span::new(start, pos),
            append_whitespace: last,
            ..Suggestion::default()
        };
    let Some((name, argument)) = typed.split_once(' ') else {
        return CATALOG
            .iter()
            .flat_map(|entry| {
                std::iter::once(entry.name)
                    .chain(entry.aliases.iter().copied())
                    .map(move |name| (name, entry))
            })
            .filter(|(name, _)| name.starts_with(typed))
            .map(|(name, entry)| {
                suggestion(
                    format!("/{name}"),
                    0,
                    Some(entry.summary),
                    !entry.argument.is_empty(),
                )
            })
            .collect();
    };
    let start = 1 + name.len() + 1;
    let values: &[&str] = match name {
        "effort" => Effort::NAMES,
        "approval" => ApprovalMode::NAMES,
        "add" => return paths(work_dir, argument, start, pos),
        _ => return Vec::new(),
    };
    values
        .iter()
        .filter(|value| value.starts_with(argument))
        .map(|value| suggestion((*value).to_owned(), start, None, false))
        .collect()
}

/// The files and directories below `work_dir` that complete `typed`, a
/// path relative to it. Nothing above it is offered: `/add` reads only
/// inside the workspace.
fn paths(work_dir: &Path, typed: &str, start: usize, pos: usize) -> Vec<Suggestion> {
    let (parent, prefix) = match typed.rfind('/') {
        Some(slash) => typed.split_at(slash + 1),
        None => ("", typed),
    };
    let below = Path::new(parent)
        .components()
        .all(|component| matches!(component, Component::Normal(_) | Component::CurDir));
    if !below {
        return Vec::new();
    }
    // A link in the way can lead elsewhere: where the names would come from
    // is asked of the file system.
    let (Ok(listed), Ok(top)) = (
        work_dir.join(parent).canonicalize(),
        work_dir.canonicalize(),
    ) else {
        return Vec::new();
    };
    if !listed.starts_with(&top) {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(&listed) else {
        return Vec::new();
    };
    let mut names: Vec<(String, bool)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            // Hidden files are offered once the dot has been typed.
            let wanted =
                name.starts_with(prefix) && (prefix.starts_with('.') || !name.starts_with('.'));
            wanted.then(|| (name, entry.path().is_dir()))
        })
        .collect();
    names.sort();
    names
        .into_iter()
        .map(|(name, is_dir)| Suggestion {
            value: format!("{parent}{name}{}", if is_dir { "/" } else { "" }),
            span: reedline::Span::new(start, pos),
            append_whitespace: false,
            ..Suggestion::default()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(work_dir: &Path, line: &str) -> Vec<String> {
        completions(work_dir, line, line.len())
            .into_iter()
            .map(|suggestion| suggestion.value)
            .collect()
    }

    #[test]
    fn a_slash_completes_the_names_of_the_commands_and_their_aliases() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(values(dir.path(), "/c"), ["/clear", "/compact", "/copy"]);
        assert_eq!(values(dir.path(), "/e"), ["/effort", "/exit"]);
        assert!(values(dir.path(), "/").len() > CATALOG.len());
        assert!(values(dir.path(), "plain text").is_empty());
        assert!(values(dir.path(), " /c").is_empty());

        let add = &completions(dir.path(), "/ad", 3)[0];
        assert_eq!(add.value, "/add");
        assert!(add.append_whitespace, "a path follows");
        assert_eq!(add.span, reedline::Span::new(0, 3));
    }

    #[test]
    fn effort_and_approval_complete_what_they_take() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            values(dir.path(), "/effort m"),
            ["minimal", "medium", "max"]
        );
        assert_eq!(values(dir.path(), "/approval a"), ["auto-edit"]);
        let level = &completions(dir.path(), "/effort hi", 10)[0];
        assert_eq!(level.span, reedline::Span::new(8, 10));
        assert!(values(dir.path(), "/model g").is_empty());
    }

    #[test]
    fn add_completes_paths_inside_the_workspace_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("work");
        std::fs::create_dir_all(root.join("src")).expect("mkdir");
        std::fs::write(root.join("src/main.rs"), "").expect("write");
        std::fs::write(root.join("README.md"), "").expect("write");
        std::fs::write(root.join(".env"), "").expect("write");
        std::fs::write(dir.path().join("outside.txt"), "").expect("write");

        assert_eq!(values(&root, "/add "), ["README.md", "src/"]);
        assert_eq!(values(&root, "/add src/m"), ["src/main.rs"]);
        assert_eq!(values(&root, "/add ."), [".env"]);
        assert!(values(&root, "/add ../o").is_empty());
        assert!(values(&root, "/add /etc/").is_empty());
    }

    #[test]
    fn ctrl_s_saves_ctrl_n_starts_anew_and_alt_enter_starts_a_line() {
        let keys = keybindings();
        let bound = |modifiers, key| keys.find_binding(modifiers, KeyCode::Char(key));
        assert_eq!(
            bound(KeyModifiers::CONTROL, 's'),
            Some(ReedlineEvent::ExecuteHostCommand("/save".to_owned()))
        );
        assert_eq!(
            bound(KeyModifiers::CONTROL, 'n'),
            Some(ReedlineEvent::ExecuteHostCommand("/clear".to_owned()))
        );
        assert_eq!(
            bound(KeyModifiers::CONTROL, 'j'),
            Some(ReedlineEvent::Edit(vec![EditCommand::InsertNewline]))
        );
        assert_eq!(
            keys.find_binding(KeyModifiers::ALT, KeyCode::Enter),
            Some(ReedlineEvent::Edit(vec![EditCommand::InsertNewline]))
        );
    }

    #[test]
    fn a_shortcut_is_a_command_and_ctrl_c_clears_before_it_leaves() {
        assert_eq!(
            heard(Ok(Signal::HostCommand("/save".to_owned()))),
            Some(Heard::Shortcut("/save".to_owned()))
        );
        assert_eq!(
            heard(Ok(Signal::Success("one \\\ntwo".to_owned()))),
            Some(Heard::Typed(Read::Line("one \ntwo".to_owned())))
        );
        assert_eq!(heard(Ok(Signal::CtrlC("half a li".to_owned()))), None);
        assert_eq!(
            heard(Ok(Signal::CtrlC(String::new()))),
            Some(Heard::Typed(Read::Interrupted))
        );
        assert_eq!(heard(Ok(Signal::CtrlD)), Some(Heard::Typed(Read::End)));
        assert_eq!(
            heard(Err(io::Error::other("the terminal is gone"))),
            Some(Heard::Typed(Read::End))
        );
    }

    #[test]
    fn a_line_ending_in_a_backslash_goes_on() {
        assert!(matches!(
            Continued.validate("first \\"),
            ValidationResult::Incomplete
        ));
        assert!(matches!(
            Continued.validate("done"),
            ValidationResult::Complete
        ));
        assert_eq!(joined("first \\\nsecond"), "first \nsecond");
        assert_eq!(joined("a path C:\\dir"), "a path C:\\dir");
    }
}
