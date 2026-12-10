//! A question to the user, shown where it arises in the transcript.
//!
//! The card shows in full what is asked about: a command is never cut, a
//! diff and source code scroll with the transcript. Its keys are those of
//! the one choice prompt every command uses.
//!
//! A card that a tool raised appears while the user may be typing. What is
//! typed then must not answer it, so the card takes a key as its answer
//! only when the keyboard has been quiet for [`QUIET`] since the card came
//! on screen. A key that comes sooner is typing: it is dropped, and from
//! then on a pause alone proves nothing, so the card takes no answer until
//! Tab says the user has turned to it. Esc and Ctrl+C are never typing and
//! decline at once.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent};
use gpterminal_agent::approval::{ApprovalRequest, MemoryRequest};
use gpterminal_ai::assist::Assessment;
use gpterminal_exec::Verdict;
use gpterminal_ui::components::{
    Answer, Choice, ChoicePrompt, CommandCard, Look, Policy, Reason, Render,
};
use gpterminal_ui::diff::{self, Gutter};
use gpterminal_ui::highlight;
use gpterminal_ui::layout::{self, Breaks};
use gpterminal_ui::style::Role;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use super::transcript::{MARGIN, Paint, block_rows, indented, led, pretty};

/// How long the keyboard has to rest before a card raised by a tool takes
/// a key as its answer.
pub(crate) const QUIET: Duration = Duration::from_millis(600);

/// The column the command card's advisory text starts in, where the risks
/// the model named are listed under it.
const ADVISORY_TEXT: usize = MARGIN + "advisory  ".len();

/// Rows the model's opinion of a command may take on its card. What the
/// policy decided has to stay in view beside it.
const ADVISORY_ROWS: usize = 6;

pub(crate) enum Asked {
    /// A tool wants to do something the approval mode asks about.
    Tool(ApprovalRequest),
    /// Ctrl+N or `/clear` on a conversation that would be lost or replaced;
    /// `detail` says which.
    NewConversation { detail: String },
}

/// Whether the model was asked what a command does, and what it said.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Explanation {
    NotAsked,
    Asking,
    Given(Assessment),
    Failed(String),
}

/// What a key or a paste is to the card on screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Taken {
    Answer(Answer),
    /// Dropped: it came while the user was typing.
    Typing,
    Nothing,
}

pub(crate) struct Card {
    /// The number the approver gave the request; 0 for a question of the
    /// UI's own.
    pub(crate) id: u64,
    pub(crate) asked: Asked,
    pub(crate) prompt: ChoicePrompt,
    question: String,
    /// What `always` would cover, when it is offered.
    always: Option<String>,
    explainable: bool,
    /// When the card came on screen, or Tab was last pressed on it.
    quiet_since: Instant,
    /// A key was dropped as typing; no answer is taken until Tab.
    typed_over: bool,
    pub(crate) explanation: Explanation,
}

/// The choice prompt of a card. Enter is never yes: the box the user types
/// messages into shares the keyboard with the card.
fn prompt(question: &str, always: Option<&str>, explainable: bool) -> ChoicePrompt {
    let mut prompt = ChoicePrompt::new(question);
    if let Some(covers) = always {
        prompt = prompt.option_labelled(Choice::Always, format!("always: {covers}"));
    }
    if explainable {
        prompt = prompt.option(Choice::Explain);
    }
    prompt
}

impl Card {
    /// The card for a tool's request. `explainable` says whether `?` can
    /// be answered: a model is at hand to explain a command.
    pub(crate) fn for_request(
        id: u64,
        request: ApprovalRequest,
        explainable: bool,
        now: Instant,
    ) -> Card {
        let question = request.question();
        let always = request.always().map(|scope| scope.describe());
        let explainable = explainable && matches!(request, ApprovalRequest::Command(_));
        Card {
            id,
            asked: Asked::Tool(request),
            prompt: prompt(&question, always.as_deref(), explainable),
            question,
            always,
            explainable,
            quiet_since: now,
            typed_over: false,
            explanation: Explanation::NotAsked,
        }
    }

    pub(crate) fn new_conversation(detail: String, now: Instant) -> Card {
        let question = "Start a new conversation?".to_owned();
        Card {
            id: 0,
            asked: Asked::NewConversation { detail },
            prompt: prompt(&question, None, false),
            question,
            always: None,
            explainable: false,
            quiet_since: now,
            typed_over: false,
            explanation: Explanation::NotAsked,
        }
    }

    /// The card has come on screen at `now`: the wait for a quiet keyboard
    /// starts there, whatever happened while it was behind another card or
    /// on a screen too small to show it.
    pub(crate) fn on_screen(&mut self, now: Instant) {
        self.quiet_since = now;
        self.typed_over = false;
    }

    /// Keys were typed over the card and it waits for Tab.
    pub(crate) fn is_typed_over(&self) -> bool {
        self.typed_over
    }

    /// Whether what arrives at `now` can be meant for the card. A question
    /// the user just asked for themselves is answered at once.
    fn is_attended(&self, now: Instant) -> bool {
        match self.asked {
            Asked::Tool(_) => {
                !self.typed_over && now.saturating_duration_since(self.quiet_since) >= QUIET
            }
            Asked::NewConversation { .. } => true,
        }
    }

    /// What `key`, pressed at `now`, is to the card.
    pub(crate) fn key(&mut self, key: KeyEvent, now: Instant) -> Taken {
        let raised_by_tool = matches!(self.asked, Asked::Tool(_));
        if raised_by_tool && key.code == KeyCode::Tab {
            // Tab is no character of a message and no answer: the user
            // turns to the card with it. The wait starts again, so that a
            // tab in text that arrives as keys opens nothing.
            if self.typed_over {
                self.on_screen(now);
            }
            return Taken::Nothing;
        }
        match self.prompt.answer(key) {
            None => Taken::Nothing,
            Some(answer) if self.is_attended(now) => Taken::Answer(answer),
            Some(_) => {
                self.typed_over = true;
                Taken::Typing
            }
        }
    }

    /// What text pasted at `now` is to the card: never a decision.
    pub(crate) fn pasted(&mut self, now: Instant) -> Taken {
        if self.is_attended(now) {
            Taken::Answer(Answer::no(Reason::Unrecognised))
        } else {
            self.typed_over = true;
            Taken::Typing
        }
    }

    /// The command `?` would have explained.
    pub(crate) fn command(&self) -> Option<&str> {
        match &self.asked {
            Asked::Tool(ApprovalRequest::Command(request)) => Some(request.verdict.command()),
            _ => None,
        }
    }

    /// What is asked about, in full.
    pub(crate) fn body(&self, paint: &Paint) -> Vec<Line<'static>> {
        let caps = paint.content_caps(0);
        // Components that bring their own two columns of indent get the
        // margin's columns to put them in.
        let look = Look::sized(
            caps.theme(paint.mode),
            caps.glyphs(),
            paint.content_width() + MARGIN,
        );
        let dim = look.style(Role::Dim);
        let labelled = |label: &str, text: String, role: Role| {
            let line = Line::from(vec![
                Span::raw(" ".repeat(MARGIN)),
                Span::styled(format!("{label:<6}"), dim),
                Span::styled(text, look.style(role)),
            ]);
            layout::wrap_line(&line, look.width(), MARGIN + 6, Breaks::Words)
        };
        let request = match &self.asked {
            Asked::Tool(request) => request,
            Asked::NewConversation { detail } => {
                let line = Line::from(vec![
                    Span::raw(" ".repeat(MARGIN)),
                    Span::raw(detail.clone()),
                ]);
                return layout::wrap_line(&line, look.width(), MARGIN, Breaks::Words);
            }
        };
        let mut lines = Vec::new();
        match request {
            ApprovalRequest::Command(request) => {
                let card = command_card(&request.verdict);
                let decided = card.render(&look).lines;
                let decided_rows = decided.len();
                lines.extend(decided);
                if let Explanation::Given(assessment) = &self.explanation {
                    // The component writes the opinion under the policy's
                    // line: the rows it adds are the opinion.
                    let with_opinion = card.advisory(
                        assessment.score,
                        assessment.level().as_str(),
                        assessment.summary.clone(),
                    );
                    let summary: Vec<Line<'static>> = with_opinion
                        .render(&look)
                        .lines
                        .into_iter()
                        .skip(decided_rows)
                        .collect();
                    // A long summary leaves half the rows to the risks.
                    let summary_rows = if assessment.risks.is_empty() {
                        ADVISORY_ROWS
                    } else {
                        ADVISORY_ROWS / 2
                    };
                    let mut opinion = first_rows(summary, summary_rows, &look);
                    for risk in &assessment.risks {
                        let line = Line::from(vec![
                            Span::raw(" ".repeat(ADVISORY_TEXT)),
                            Span::styled(format!("{} {risk}", look.glyphs.bullet), dim),
                        ]);
                        opinion.extend(layout::wrap_line(
                            &line,
                            look.width(),
                            ADVISORY_TEXT + 2,
                            Breaks::Words,
                        ));
                    }
                    lines.extend(first_rows(opinion, ADVISORY_ROWS, &look));
                }
                match &self.explanation {
                    Explanation::Asking => lines.extend(labelled(
                        "note",
                        format!("asking the model what this does{}", look.glyphs.ellipsis),
                        Role::Dim,
                    )),
                    Explanation::Failed(reason) => lines.extend(labelled(
                        "note",
                        format!("no explanation: {reason}"),
                        Role::Dim,
                    )),
                    Explanation::NotAsked | Explanation::Given(_) => {}
                }
                lines.extend(labelled("in", request.cwd.display().to_string(), Role::Dim));
                if !request.outside_paths.is_empty() {
                    lines.extend(labelled(
                        "note",
                        format!(
                            "reaches outside the workspace: {}",
                            request.outside_paths.join(", ")
                        ),
                        Role::Caution,
                    ));
                }
            }
            ApprovalRequest::FileWrite(request) => {
                if let Some(sensitive) = request.sensitive {
                    lines.extend(labelled(
                        "note",
                        format!("sensitive path: {}", sensitive.describe()),
                        Role::Caution,
                    ));
                }
                // The diff's own heading names the file and says when it
                // is new.
                let files = diff::parse(&request.diff);
                if files.is_empty() {
                    let path = request.path.display();
                    let nothing_to_show = if request.is_new_file() {
                        format!("{path} would be created empty")
                    } else {
                        format!("{path} would not change")
                    };
                    lines.extend(labelled("note", nothing_to_show, Role::Body));
                } else {
                    lines.extend(indented(
                        diff::render(&files, &caps, paint.mode, Gutter::LineNumbers),
                        MARGIN,
                    ));
                }
            }
            ApprovalRequest::Code(request) => match &request.policy {
                // A shell script is a command: the policy has read it.
                Some(verdict) => lines.extend(command_card(verdict).render(&look).lines),
                None => {
                    lines.extend(labelled(
                        "with",
                        request.program.display().to_string(),
                        Role::Dim,
                    ));
                    let rule = Span::styled(format!("{} ", look.glyphs.vertical_rule), dim);
                    let code_caps = paint.content_caps(2);
                    for row in highlight::highlight(
                        &request.source,
                        &request.language,
                        &code_caps,
                        paint.mode,
                    ) {
                        let rows = layout::wrap_line(
                            &row,
                            usize::from(code_caps.width),
                            0,
                            Breaks::Anywhere,
                        );
                        lines.extend(rows.into_iter().map(|row| led(MARGIN, Some(&rule), row)));
                    }
                }
            },
            ApprovalRequest::Mcp(request) => {
                lines.extend(labelled(
                    "tool",
                    format!("{} {} {}", request.server, look.glyphs.info, request.tool),
                    Role::Strong,
                ));
                let arguments = pretty(&request.arguments.to_string());
                for row in block_rows(&arguments, paint.content_width().saturating_sub(2), dim) {
                    lines.push(led(MARGIN + 2, None, row));
                }
            }
            ApprovalRequest::Memory(MemoryRequest::Save { key, value }) => {
                lines.extend(labelled("key", key.clone(), Role::Strong));
                let body = look.style(Role::Body);
                for row in block_rows(value, paint.content_width().saturating_sub(2), body) {
                    lines.push(led(MARGIN + 2, None, row));
                }
            }
            ApprovalRequest::Memory(MemoryRequest::Delete { key }) => {
                lines.extend(labelled("key", key.clone(), Role::Strong));
            }
            ApprovalRequest::PrivateFetch(request) => {
                lines.extend(labelled("url", request.url.clone(), Role::Body));
                lines.extend(labelled(
                    "note",
                    format!(
                        "{} is a loopback, private or link-local address",
                        request.host
                    ),
                    Role::Caution,
                ));
            }
        }
        // A diff may end in an empty row; the question follows directly.
        let is_blank =
            |line: &Line<'_>| line.spans.iter().all(|span| span.content.trim().is_empty());
        while lines.last().is_some_and(is_blank) {
            lines.pop();
        }
        lines
    }

    /// The question and its keys, the card's bottom edge, in `rows` rows
    /// when that can be done. A question too long for them loses its middle
    /// and keeps the keys: what it names is in the card above, which
    /// scrolls, and the keys are nowhere else.
    pub(crate) fn prompt_lines(&self, paint: &Paint, rows: usize) -> Vec<Line<'static>> {
        let look = paint.look();
        let width = paint.content_width() + MARGIN;
        let wrapped = |prompt: &ChoicePrompt| {
            layout::wrap_line(&prompt.line(&look), width, MARGIN, Breaks::Words)
        };
        let mut lines = wrapped(&self.prompt);
        if lines.len() <= rows {
            return lines;
        }
        let question = layout::visible(&self.question, 0);
        let question = Span::raw(question.as_ref());
        let clusters: Vec<&str> = question
            .styled_graphemes(Style::new())
            .map(|cluster| cluster.symbol)
            .collect();
        // No more of the question than the rows could hold without the
        // keys, and less by an eighth until it fits with them.
        let mut kept = clusters.len().saturating_sub(1).min(rows * width);
        loop {
            // The end of a question is the file, the tool or the host it
            // asks about: it keeps the larger part.
            let head = kept / 3;
            let tail = clusters.len() - (kept - head);
            let shortened = format!(
                "{}{}{}",
                clusters[..head].concat(),
                look.glyphs.ellipsis,
                clusters[tail..].concat()
            );
            lines = wrapped(&prompt(
                &shortened,
                self.always.as_deref(),
                self.explainable,
            ));
            if lines.len() <= rows || kept == 0 {
                return lines;
            }
            kept = kept * 7 / 8;
        }
    }
}

/// The first `keep` of `rows`, the last of them ending in an ellipsis when
/// rows were left out.
fn first_rows(mut rows: Vec<Line<'static>>, keep: usize, look: &Look) -> Vec<Line<'static>> {
    if rows.len() <= keep {
        return rows;
    }
    rows.truncate(keep);
    if let Some(last) = rows.last_mut() {
        let ellipsis = look.glyphs.ellipsis;
        let room = look.width().saturating_sub(layout::width(ellipsis));
        let mut cut = layout::truncate(last, room, "");
        cut.spans
            .push(Span::styled(ellipsis, look.style(Role::Dim)));
        *last = cut;
    }
    rows
}

fn command_card(verdict: &Verdict) -> CommandCard {
    let policy = if verdict.is_denied() {
        Policy::Blocked
    } else if verdict.is_read_only() {
        Policy::ReadOnly
    } else if verdict.is_allowed() {
        Policy::Allowed
    } else {
        Policy::NeedsConfirmation
    };
    CommandCard::new(verdict.command()).policy(policy, verdict.reasons().iter().cloned())
}
