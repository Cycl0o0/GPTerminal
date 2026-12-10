//! The learner's terminal: how the practice loop looks, and the line
//! editor behind `learn ❯`.
//!
//! The lesson is printed on standard output and stays in the scrollback;
//! the prompt, the spinner and questions are on standard error, like every
//! prompt of the program.

use std::borrow::Cow;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use crossterm::execute;
use gpterminal_exec::{Decision, Verdict};
use gpterminal_ui::components::{
    Choice, ChoicePrompt, CommandCard, Heading, Look, Policy as CardPolicy, Render, Spinner, Status,
};
use gpterminal_ui::layout::{self, Breaks};
use gpterminal_ui::term::Live;
use gpterminal_ui::{Caps, MarkdownStream, Role, Term, Theme, ansi, markdown};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span, Text};
use reedline::{
    Completer, CompletionResult, Prompt, PromptEditMode, PromptHistorySearch,
    PromptHistorySearchStatus, Reedline, Signal, Suggestion,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::lesson::Step;
use super::session::{Console, Offer, Place, Show, Typed};
use super::store::{MAX_HISTORY, Tally};
use crate::line_editor;

#[cfg(test)]
mod tests;

const INDENT: &str = "  ";
const TASK_LABEL: &str = "Try it";

/// The practice loop on a terminal.
pub struct TerminalConsole<'a> {
    term: &'a Term,
    /// Cancelled when the command has to stop: a read then ends.
    stop: CancellationToken,
    editor: LineEditor,
    spinner: Option<Spinner>,
    answer: Option<(MarkdownStream, Live<'a>)>,
    /// A command's output ended without a line break.
    midline: bool,
}

impl<'a> TerminalConsole<'a> {
    /// `posix` says the lines are read by a POSIX shell, which decides how
    /// a completed file name is quoted. `history` is what the learner typed
    /// at the lesson's prompt before, oldest first.
    pub fn open(
        term: &'a Term,
        stop: CancellationToken,
        posix: bool,
        history: &[String],
    ) -> io::Result<TerminalConsole<'a>> {
        Ok(TerminalConsole {
            term,
            stop,
            editor: LineEditor::start(term.err().theme(), posix, history.to_vec())?,
            spinner: None,
            answer: None,
            midline: false,
        })
    }

    /// Ends whatever was being drawn in place, so that the next thing is
    /// printed on a line of its own.
    fn settle(&mut self) {
        self.spinner = None;
        if self.midline {
            let _ = self.term.out().raw_bytes(b"\n");
            self.midline = false;
        }
    }

    /// Prints what is left of the tutor's answer, and a blank line that
    /// sets it off from the prompt.
    fn end_answer(&mut self) {
        if let Some((mut stream, mut live)) = self.answer.take() {
            live.clear();
            let out = self.term.out();
            let _ = out.text(indented(stream.finish()));
            let _ = out.blank();
        }
    }
}

#[async_trait]
impl Console for TerminalConsole<'_> {
    async fn read_line(&mut self, place: Place<'_>) -> Typed {
        self.end_answer();
        self.settle();
        let err = self.term.err();
        let ask = Ask {
            prompt: prompt_text(place.within, &err.look(), &err.caps()),
            here: Here {
                top: place.top.to_path_buf(),
                dir: place.dir.to_path_buf(),
            },
        };
        self.editor.read(ask, &self.stop).await
    }

    async fn confirm(&mut self, verdict: &Verdict) -> bool {
        self.settle();
        let card = CommandCard::new(verdict.command())
            .policy(CardPolicy::NeedsConfirmation, verdict.reasons().to_vec());
        let _ = self.term.err().show(&card);
        let question = ChoicePrompt::new("Run it?")
            .option(Choice::Yes)
            .option(Choice::No);
        let term = self.term.clone();
        tokio::task::spawn_blocking(move || question.ask(&term))
            .await
            .is_ok_and(|answer| answer.is_yes())
    }

    async fn approve(&mut self, setup: &[Verdict], check: Option<&Verdict>) -> bool {
        self.settle();
        let err = self.term.err();
        let card = |verdict: &Verdict| {
            let card = CommandCard::new(verdict.command());
            // A line the policy wants confirmed says why; the others hold
            // nothing more to read.
            if verdict.decision() == Decision::NeedsConfirm {
                card.policy(CardPolicy::NeedsConfirmation, verdict.reasons().to_vec())
            } else {
                card
            }
        };
        if !setup.is_empty() {
            let _ = err.show(&Status::info("the exercise is set up with"));
            for verdict in setup {
                let _ = err.show(&card(verdict));
            }
        }
        if let Some(check) = check {
            let _ = err.show(&Status::info("an attempt is checked with"));
            let _ = err.show(&card(check));
        }
        let lines = setup.len() + usize::from(check.is_some());
        let question = ChoicePrompt::new(if lines == 1 {
            "Run it in the practice directory?"
        } else {
            "Run them in the practice directory?"
        })
        .option(Choice::Yes)
        .option(Choice::No);
        let term = self.term.clone();
        let allowed = tokio::task::spawn_blocking(move || question.ask(&term))
            .await
            .is_ok_and(|answer| answer.is_yes());
        let _ = err.blank();
        allowed
    }

    fn show(&mut self, item: Show<'_>) {
        let out = self.term.out();
        let err = self.term.err();
        // A terminal that is gone cannot be told so; the loop ends at its
        // next read.
        let _ = match item {
            Show::Output(bytes) => {
                self.spinner = None;
                if let Some(last) = bytes.last() {
                    self.midline = *last != b'\n';
                }
                out.raw_bytes(bytes)
            }
            Show::Waiting(label) => {
                self.settle();
                self.spinner = Some(Spinner::start(self.term, label));
                Ok(())
            }
            Show::AnswerText(piece) => {
                self.settle();
                let (stream, live) = self.answer.get_or_insert_with(|| {
                    let _ = out.blank();
                    (
                        MarkdownStream::new(&narrowed(out.caps()), self.term.theme_mode()),
                        out.live(),
                    )
                });
                let finished = stream.push(piece);
                let printed = out.text(indented(finished));
                live.update(&indented(stream.tail().to_vec()));
                printed
            }
            Show::AnswerEnd => {
                self.settle();
                self.end_answer();
                Ok(())
            }
            Show::Opening { title, summary } => {
                self.settle();
                let look = out.look();
                let mut lines = lines_of(&Heading::new(title), &look);
                if !summary.is_empty() {
                    lines.extend(body(summary, &look).lines);
                }
                out.text(lines)
            }
            Show::Step {
                number,
                total,
                step,
            } => {
                self.settle();
                out.text(step_text(number, total, step, &out.look(), self.term))
            }
            Show::Offer(offer) => {
                self.settle();
                out.text(offer_text(offer, &out.look()))
            }
            Show::Correct { remark } => {
                self.settle();
                out.show(&Status::success("correct"))
                    .and_then(|()| match remark {
                        Some(remark) => out.text(body(remark, &out.look())),
                        None => Ok(()),
                    })
            }
            Show::NotYet { remark } => {
                self.settle();
                out.show(&Status::failure("not yet"))
                    .and_then(|()| out.text(body(remark, &out.look())))
            }
            Show::Hint {
                number,
                total,
                text,
            } => {
                self.settle();
                let look = out.look();
                let line = Line::from(vec![
                    Span::raw(INDENT),
                    Span::styled(format!("hint {number} of {total}  "), look.style(Role::Dim)),
                    Span::raw(text.to_owned()),
                ]);
                out.text(layout::wrap_line(
                    &line,
                    look.prose_width(),
                    INDENT.len(),
                    Breaks::Words,
                ))
            }
            Show::Solution(command) => {
                self.settle();
                out.show(&CommandCard::new(command))
            }
            Show::Note(text) => {
                self.settle();
                err.show(&Status::info(text))
            }
            Show::Caution(text) => {
                self.settle();
                err.show(&Status::caution(text))
            }
            Show::Cancelled => {
                // The terminal echoed the key as `^C` where the cursor
                // stood. A spinner or an answer drawn in place is erased
                // with it; otherwise the echo stays, as in a shell, and the
                // note goes on the line after it.
                let drawn = self.spinner.is_some() || self.answer.is_some();
                self.end_answer();
                self.midline |= !drawn;
                self.settle();
                err.show(&Status::info("cancelled"))
            }
            Show::Complete { tally, recap } => {
                self.settle();
                let look = out.look();
                let mut lines = lines_of(&Heading::new(completion_line(&tally, &look)), &look);
                if !recap.is_empty() {
                    lines.push(Line::default());
                    lines.extend(markdown::render(recap, &out.caps(), self.term.theme_mode()));
                }
                out.text(lines)
            }
        };
    }
}

fn lines_of(component: &dyn Render, look: &Look) -> Vec<Line<'static>> {
    component.render(look).lines
}

/// `Lesson complete · 5 of 6 exercises solved, 1 skipped`.
pub fn completion_line(tally: &Tally, look: &Look) -> String {
    if tally.exercises == 0 {
        return "Lesson complete".to_owned();
    }
    let plural = if tally.exercises == 1 { "" } else { "s" };
    let mut line = format!(
        "Lesson complete {} {} of {} exercise{plural} solved",
        look.glyphs.info, tally.solved, tally.exercises
    );
    if tally.skipped > 0 {
        line.push_str(&format!(", {} skipped", tally.skipped));
    }
    if tally.revealed > 0 {
        line.push_str(&format!(", {} shown", tally.revealed));
    }
    line
}

/// The terminal two columns narrower: what is rendered for it is indented.
fn narrowed(mut caps: Caps) -> Caps {
    caps.width = caps.width.saturating_sub(INDENT.len() as u16);
    caps
}

fn indented(lines: Vec<Line<'static>>) -> Text<'static> {
    lines
        .into_iter()
        .map(|mut line| {
            if !line.spans.is_empty() {
                line.spans.insert(0, Span::raw(INDENT));
            }
            line
        })
        .collect::<Vec<_>>()
        .into()
}

/// Plain text under a verdict, indented and wrapped.
fn body(text: &str, look: &Look) -> Text<'static> {
    let line = Line::from(vec![Span::raw(INDENT), Span::raw(text.to_owned())]);
    layout::wrap_line(&line, look.prose_width(), INDENT.len(), Breaks::Words).into()
}

/// A step as the learner meets it: heading, explanation, example.
fn step_text(number: usize, total: usize, step: &Step, look: &Look, term: &Term) -> Text<'static> {
    let dim = look.style(Role::Dim);
    let heading = format!(
        "Step {number} of {total} {} {}",
        look.glyphs.info, step.title
    );
    let mut lines = lines_of(&Heading::new(heading), look);
    lines.push(Line::default());
    lines.extend(
        indented(markdown::render(
            &step.explain,
            &narrowed(term.out().caps()),
            term.theme_mode(),
        ))
        .lines,
    );
    if let Some(example) = &step.example {
        lines.push(Line::default());
        lines.extend(lines_of(&CommandCard::new(example.command.as_str()), look));
        if !example.explain.is_empty() {
            let explain = Line::from(vec![
                Span::raw(INDENT),
                Span::styled(example.explain.clone(), dim),
            ]);
            lines.extend(layout::wrap_line(
                &explain,
                look.prose_width(),
                INDENT.len(),
                Breaks::Words,
            ));
        }
    }
    lines.push(Line::default());
    lines.into()
}

/// What there is to do at a step, and what can be typed.
fn offer_text(offer: Offer<'_>, look: &Look) -> Text<'static> {
    let dim = look.style(Role::Dim);
    let mut lines = Vec::new();
    let hang = TASK_LABEL.len() + INDENT.len();
    let commands: &[(&str, &str)] = match offer {
        Offer::Exercise(exercise) => {
            let task = Line::from(vec![
                Span::styled(
                    TASK_LABEL,
                    look.style(Role::Accent).add_modifier(Modifier::BOLD),
                ),
                Span::raw(INDENT),
                Span::raw(exercise.task.clone()),
            ]);
            lines.extend(layout::wrap_line(
                &task,
                look.prose_width(),
                hang,
                Breaks::Words,
            ));
            &[
                ("hint", ""),
                ("skip", ""),
                ("solution", ""),
                ("?", "ask a question"),
                ("quit", ""),
            ]
        }
        Offer::LeftOut(why) => {
            let note = Line::from(Span::styled(
                format!(
                    "{} this step's exercise is left out: {why}",
                    look.glyphs.info
                ),
                dim,
            ));
            lines.extend(layout::wrap_line(
                &note,
                look.prose_width(),
                INDENT.len(),
                Breaks::Words,
            ));
            &[
                ("enter", "next"),
                ("solution", ""),
                ("?", "ask a question"),
                ("back", ""),
                ("quit", ""),
            ]
        }
        Offer::Concept => &[
            ("enter", "next"),
            ("?", "ask a question"),
            ("back", ""),
            ("quit", ""),
        ],
    };
    let lead = match offer {
        Offer::Exercise(_) => " ".repeat(hang),
        Offer::Concept | Offer::LeftOut(_) => String::new(),
    };
    lines.push(commands_line(&lead, commands, look));
    lines.push(Line::default());
    lines.into()
}

/// `hint · skip · solution · ? ask a question · quit`: what can be typed
/// at the prompt besides a command.
fn commands_line(lead: &str, commands: &[(&str, &str)], look: &Look) -> Line<'static> {
    let dim = look.style(Role::Dim);
    let mut line = Line::from(Span::raw(lead.to_owned()));
    for (index, (word, does)) in commands.iter().enumerate() {
        if index > 0 {
            line.spans
                .push(Span::styled(format!(" {} ", look.glyphs.info), dim));
        }
        line.spans
            .push(Span::styled((*word).to_owned(), look.style(Role::Key)));
        if !does.is_empty() {
            line.spans.push(Span::styled(format!(" {does}"), dim));
        }
    }
    layout::truncate(&line, look.width(), look.glyphs.ellipsis)
}

/// `learn ❯ `, with the directory the learner has moved into, as the
/// escape sequences the editor prints.
fn prompt_text(within: &str, look: &Look, caps: &Caps) -> String {
    let mut spans = vec![Span::styled("learn ", look.style(Role::Dim))];
    if !within.is_empty() {
        spans.push(Span::raw(format!("{within} ")));
    }
    spans.push(Span::styled(look.glyphs.prompt, look.style(Role::Accent)));
    spans.push(Span::raw(" "));
    ansi::line_to_ansi(&layout::clean(&Line::from(spans)), caps)
}

/// One read at the prompt.
struct Ask {
    prompt: String,
    here: Here,
}

/// Where file names are completed from.
#[derive(Debug, Default)]
struct Here {
    /// The step's directory: nothing above it is offered.
    top: PathBuf,
    /// The learner's working directory.
    dir: PathBuf,
}

/// The line editor. It is not `Send`, so it lives on a thread of its own,
/// which reads one line per [`Ask`] and ends when the console is dropped.
struct LineEditor {
    asks: std::sync::mpsc::Sender<Ask>,
    answers: mpsc::UnboundedReceiver<Typed>,
}

impl LineEditor {
    fn start(theme: Theme, posix: bool, history: Vec<String>) -> io::Result<LineEditor> {
        let (asks, asked) = std::sync::mpsc::channel::<Ask>();
        let (answers, answered) = mpsc::unbounded_channel();
        std::thread::Builder::new()
            .name("learn-prompt".to_owned())
            .spawn(move || {
                let here = Arc::new(Mutex::new(Here::default()));
                let mut line = editor(
                    theme,
                    FileNames {
                        here: Arc::clone(&here),
                        posix,
                    },
                    &history,
                );
                for ask in asked {
                    *here.lock().unwrap_or_else(PoisonError::into_inner) = ask.here;
                    let prompt = LearnPrompt(ask.prompt);
                    let typed = loop {
                        match line.read_line(&prompt) {
                            Ok(Signal::Success(text)) => break Typed::Line(text),
                            // Ctrl-C on a line with text in it clears the line.
                            Ok(Signal::CtrlC(typed)) if typed.is_empty() => {
                                break Typed::Interrupted;
                            }
                            Ok(Signal::CtrlD) | Err(_) => break Typed::End,
                            Ok(_) => {}
                        }
                    };
                    if answers.send(typed).is_err() {
                        break;
                    }
                }
            })?;
        Ok(LineEditor {
            asks,
            answers: answered,
        })
    }

    /// Reads one line. When `stop` is cancelled first, the read is given
    /// up: the editor's thread is left at its prompt, which ends with the
    /// process, and the terminal is put back the way the editor found it.
    async fn read(&mut self, ask: Ask, stop: &CancellationToken) -> Typed {
        if self.asks.send(ask).is_err() {
            return Typed::End;
        }
        tokio::select! {
            typed = self.answers.recv() => typed.unwrap_or(Typed::End),
            () = stop.cancelled() => {
                line_editor::release_terminal();
                let _ = execute!(io::stderr(), crossterm::style::Print("\r\n"));
                Typed::End
            }
        }
    }
}

/// The learner's tries at this lesson are kept with the lesson, not in a
/// history file of their own: the editor holds them in memory.
fn editor(theme: Theme, completer: FileNames, typed: &[String]) -> Reedline {
    line_editor::editor(
        theme,
        Box::new(completer),
        line_editor::keybindings(),
        typed,
        MAX_HISTORY,
    )
}

/// The prompt, styled already: the editor must not colour it again.
struct LearnPrompt(String);

impl Prompt for LearnPrompt {
    fn render_prompt_left(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.0)
    }

    fn render_prompt_right(&self) -> Cow<'_, str> {
        Cow::Borrowed("")
    }

    fn render_prompt_indicator(&self, _mode: PromptEditMode) -> Cow<'_, str> {
        Cow::Borrowed("")
    }

    fn render_prompt_multiline_indicator(&self) -> Cow<'_, str> {
        Cow::Borrowed("  ")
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

/// Completes the word at the cursor to the files of the directory the
/// learner is in. Only names inside the step's directory are offered: the
/// lesson happens there.
struct FileNames {
    here: Arc<Mutex<Here>>,
    posix: bool,
}

impl Completer for FileNames {
    fn complete(&mut self, line: &str, pos: usize) -> CompletionResult {
        let here = self.here.lock().unwrap_or_else(PoisonError::into_inner);
        CompletionResult::fresh(file_names(&here.top, &here.dir, line, pos, self.posix))
    }
}

fn file_names(top: &Path, dir: &Path, line: &str, pos: usize, posix: bool) -> Vec<Suggestion> {
    let before = &line[..pos.min(line.len())];
    let start = word_start(before, posix);
    let typed = &before[start..];
    // `~` is the shell's to expand, to a directory that is not the
    // lesson's.
    if posix && typed.starts_with('~') {
        return Vec::new();
    }
    let word = if posix {
        unescaped(typed)
    } else {
        typed.to_owned()
    };
    let (parent, prefix) = match word.rfind('/') {
        Some(slash) => word.split_at(slash + 1),
        None => ("", word.as_str()),
    };
    let below = Path::new(parent)
        .components()
        .all(|component| matches!(component, Component::Normal(_) | Component::CurDir));
    if !below {
        return Vec::new();
    }
    // A link in the way can lead elsewhere: where the names would come
    // from is asked of the file system.
    let (Ok(listed), Ok(top)) = (dir.join(parent).canonicalize(), top.canonicalize()) else {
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
    let written = |name: &str| {
        if posix { quoted(name) } else { name.to_owned() }
    };
    let parent = written(parent);
    names
        .into_iter()
        .map(|(name, is_dir)| {
            let name = written(&name);
            Suggestion {
                value: format!("{parent}{name}{}", if is_dir { "/" } else { "" }),
                span: reedline::Span::new(start, pos),
                append_whitespace: !is_dir,
                ..Suggestion::default()
            }
        })
        .collect()
}

/// Where the word that ends `before` starts. In a POSIX line a backslash
/// makes the character after it part of the word, a space too.
fn word_start(before: &str, posix: bool) -> usize {
    let mut start = 0;
    let mut escaped = false;
    for (index, c) in before.char_indices() {
        if escaped {
            escaped = false;
        } else if posix && c == '\\' {
            escaped = true;
        } else if c.is_whitespace() {
            start = index + c.len_utf8();
        }
    }
    start
}

/// A word of a POSIX line as the shell reads it: each backslash dropped
/// and the character after it kept.
fn unescaped(typed: &str) -> String {
    let mut word = String::with_capacity(typed.len());
    let mut chars = typed.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            word.extend(chars.next());
        } else {
            word.push(c);
        }
    }
    word
}

/// `name` with a backslash before every character a POSIX shell would not
/// take as part of a word.
fn quoted(name: &str) -> String {
    let mut quoted = String::with_capacity(name.len());
    for c in name.chars() {
        if c.is_whitespace() || "\\'\"`$&|;<>()[]{}*?!#~".contains(c) {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    quoted
}
