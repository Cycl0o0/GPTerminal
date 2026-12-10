//! What the conversation shows, entry by entry, and the rows each entry
//! takes at the current width.
//!
//! Rows are drawn once and kept: an event redraws the entry it changed and
//! nothing else, so the cost of a streamed token does not grow with the
//! conversation. The answer being written is drawn by the same markdown
//! code as a finished one, which is why nothing jumps when it completes.

use std::time::{Duration, Instant};

use gpterminal_agent::toolbox::{ToolOutcome, ToolStatus};
use gpterminal_core::settings::ThemeMode;
use gpterminal_ui::components::{ErrorBlock, KeyValues, Look, Render, Status, Table};
use gpterminal_ui::diff::{self, FileDiff, Gutter};
use gpterminal_ui::layout::{self, Breaks};
use gpterminal_ui::markdown::{self, MarkdownStream};
use gpterminal_ui::style::{Caps, Role};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use serde_json::Value;

use gpterminal_ui::units;

use crate::calls;

/// Columns left free before every row.
pub(crate) const MARGIN: usize = 2;

/// Rows of a running command's output shown under its line.
const LIVE_OUTPUT_ROWS: usize = 5;

/// How much of a running tool's output is kept for the live rows and the
/// expanded view. The result that replaces it is bounded by the tool layer.
const LIVE_OUTPUT_BYTES: usize = 64 * 1024;

/// How the transcript is drawn.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Paint {
    /// The screen's colours and glyphs; `width` is the columns of the
    /// transcript.
    pub(crate) caps: Caps,
    pub(crate) mode: ThemeMode,
    /// Tool calls show their whole input and output.
    pub(crate) tool_detail: bool,
    /// Reasoning is shown in full, not as one line.
    pub(crate) thinking: bool,
}

impl Paint {
    pub(crate) fn width(&self) -> usize {
        usize::from(self.caps.width)
    }

    /// The columns between the margin and the last column, which stays free
    /// so that no terminal wraps a full row.
    pub(crate) fn content_width(&self) -> usize {
        self.width().saturating_sub(MARGIN + 1).max(1)
    }

    /// The capabilities for something drawn `inset` columns inside the
    /// margin.
    pub(crate) fn content_caps(&self, inset: usize) -> Caps {
        let width = self.content_width().saturating_sub(inset).max(1);
        Caps {
            width: u16::try_from(width).unwrap_or(u16::MAX),
            ..self.caps
        }
    }

    pub(crate) fn look(&self) -> Look {
        let caps = self.content_caps(0);
        Look::sized(
            caps.theme(self.mode),
            caps.glyphs(),
            usize::from(caps.width),
        )
    }
}

/// The model's answer, as markdown.
pub(crate) struct Answer {
    source: String,
    /// The stream that draws the answer while it is being written.
    live: Option<Box<MarkdownStream>>,
    /// The rows of the live answer that will not change any more.
    settled: Vec<Line<'static>>,
    /// The width `live` and `settled` were drawn for.
    drawn_for: u16,
}

impl Answer {
    pub(crate) fn finished(source: impl Into<String>) -> Answer {
        Answer {
            source: source.into(),
            live: None,
            settled: Vec::new(),
            drawn_for: 0,
        }
    }

    fn started(paint: &Paint) -> Answer {
        let caps = paint.content_caps(0);
        Answer {
            source: String::new(),
            live: Some(Box::new(MarkdownStream::new(&caps, paint.mode))),
            settled: Vec::new(),
            drawn_for: caps.width,
        }
    }

    #[cfg(test)]
    pub(crate) fn source(&self) -> &str {
        &self.source
    }

    pub(crate) fn is_live(&self) -> bool {
        self.live.is_some()
    }

    fn push(&mut self, delta: &str, paint: &Paint) {
        self.source.push_str(delta);
        match &mut self.live {
            Some(stream) if self.drawn_for == paint.content_caps(0).width => {
                self.settled.extend(stream.push(delta));
            }
            // Drawn for another width, or not live: the next layout draws
            // the source afresh.
            _ => self.drawn_for = 0,
        }
    }

    fn finish(&mut self) {
        self.live = None;
        self.settled = Vec::new();
    }

    fn lines(&mut self, paint: &Paint) -> Vec<Line<'static>> {
        let caps = paint.content_caps(0);
        let Some(stream) = &mut self.live else {
            return markdown::render(&self.source, &caps, paint.mode);
        };
        if self.drawn_for != caps.width {
            **stream = MarkdownStream::new(&caps, paint.mode);
            self.settled = stream.push(&self.source);
            self.drawn_for = caps.width;
        }
        let mut lines = self.settled.clone();
        lines.extend(stream.tail().iter().cloned());
        lines
    }
}

/// The model's reasoning before an answer or a tool call.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Thought {
    pub(crate) text: String,
    pub(crate) started: Instant,
    /// `None` while the reasoning is still arriving.
    pub(crate) took: Option<Duration>,
}

/// One call of a tool: what it was given and how it ended.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ToolCall {
    pub(crate) id: String,
    pub(crate) name: String,
    /// The JSON text as the model wrote it.
    pub(crate) arguments: String,
    /// What the tool printed while it ran.
    pub(crate) output: String,
    /// `None` while the call runs.
    pub(crate) outcome: Option<ToolOutcome>,
    /// The answers given to what the call asked the user, one row each.
    pub(crate) records: Vec<Line<'static>>,
}

impl ToolCall {
    pub(crate) fn started(id: &str, name: &str, arguments: &str) -> ToolCall {
        ToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments: arguments.to_owned(),
            output: String::new(),
            outcome: None,
            records: Vec::new(),
        }
    }

    pub(crate) fn push_output(&mut self, chunk: &str) {
        self.output.push_str(chunk);
        if self.output.len() > LIVE_OUTPUT_BYTES {
            let mut cut = self.output.len() - LIVE_OUTPUT_BYTES;
            while !self.output.is_char_boundary(cut) {
                cut += 1;
            }
            self.output.drain(..cut);
        }
    }
}

pub(crate) enum Entry {
    User(String),
    Answer(Answer),
    Thought(Thought),
    Tool(ToolCall),
    Status(Status),
    Failure(ErrorBlock),
    Table(Table),
    KeyValues(KeyValues),
    Diff(Vec<FileDiff>),
    /// Output of a program, kept in its columns.
    Output(String),
    /// The answer given to a question no tool call is open for.
    Record(Line<'static>),
}

impl Entry {
    /// One-line entries of the same weight stand together; everything else
    /// is set apart by a blank row.
    fn is_compact(&self) -> bool {
        matches!(
            self,
            Entry::Thought(_) | Entry::Tool(_) | Entry::Status(_) | Entry::Record(_)
        )
    }

    /// Whether the rows depend on the time, not only on the entry.
    fn is_ticking(&self) -> bool {
        matches!(self, Entry::Thought(Thought { took: None, .. }))
    }
}

struct Slot {
    entry: Entry,
    lines: Vec<Line<'static>>,
    /// A blank row stands before the entry.
    gap: bool,
    stale: bool,
}

pub(crate) struct Transcript {
    slots: Vec<Slot>,
    paint: Paint,
    total: usize,
}

impl Transcript {
    pub(crate) fn new(paint: Paint) -> Transcript {
        Transcript {
            slots: Vec::new(),
            paint,
            total: 0,
        }
    }

    pub(crate) fn paint(&self) -> &Paint {
        &self.paint
    }

    /// Changes how the transcript is drawn; every entry is drawn again.
    pub(crate) fn set_paint(&mut self, paint: Paint) {
        if paint != self.paint {
            self.paint = paint;
            for slot in &mut self.slots {
                slot.stale = true;
            }
        }
    }

    pub(crate) fn push(&mut self, entry: Entry) {
        let gap = self
            .slots
            .last()
            .is_some_and(|last| !(last.entry.is_compact() && entry.is_compact()));
        self.slots.push(Slot {
            entry,
            lines: Vec::new(),
            gap,
            stale: true,
        });
    }

    pub(crate) fn clear(&mut self) {
        self.slots.clear();
        self.total = 0;
    }

    pub(crate) fn entries(&self) -> impl DoubleEndedIterator<Item = &Entry> {
        self.slots.iter().map(|slot| &slot.entry)
    }

    /// Adds to the answer being written, starting one when there is none.
    ///
    /// The turn closes the answer before it adds an entry of its own (a
    /// tool call, a notice), so what stands after a live answer was put
    /// there by the user meanwhile, such as the reply to a command: the
    /// answer goes on above it rather than in a second entry.
    pub(crate) fn write_answer(&mut self, delta: &str) {
        let paint = self.paint;
        let live = self
            .slots
            .iter()
            .rposition(|slot| matches!(&slot.entry, Entry::Answer(answer) if answer.is_live()));
        let index = match live {
            Some(index) => index,
            None => {
                self.push(Entry::Answer(Answer::started(&paint)));
                self.slots.len() - 1
            }
        };
        let slot = &mut self.slots[index];
        if let Entry::Answer(answer) = &mut slot.entry {
            answer.push(delta, &paint);
            slot.stale = true;
        }
    }

    /// Ends the answer being written. One that said nothing leaves no entry.
    pub(crate) fn finish_answer(&mut self) {
        let Some(index) = self
            .slots
            .iter()
            .rposition(|slot| matches!(&slot.entry, Entry::Answer(answer) if answer.is_live()))
        else {
            return;
        };
        let Entry::Answer(answer) = &mut self.slots[index].entry else {
            return;
        };
        if answer.source.trim().is_empty() {
            self.remove(index);
        } else {
            answer.finish();
            self.slots[index].stale = true;
        }
    }

    /// Adds to the reasoning that is arriving, starting an entry when there
    /// is none.
    pub(crate) fn think(&mut self, delta: &str, now: Instant) {
        if !matches!(
            self.slots.last(),
            Some(Slot {
                entry: Entry::Thought(Thought { took: None, .. }),
                ..
            })
        ) {
            self.push(Entry::Thought(Thought {
                text: String::new(),
                started: now,
                took: None,
            }));
        }
        if let Some(Slot {
            entry: Entry::Thought(thought),
            stale,
            ..
        }) = self.slots.last_mut()
        {
            thought.text.push_str(delta);
            *stale = true;
        }
    }

    /// Ends the reasoning that was arriving.
    pub(crate) fn finish_thought(&mut self, now: Instant) {
        for slot in self.slots.iter_mut().rev() {
            if let Entry::Thought(thought) = &mut slot.entry
                && thought.took.is_none()
            {
                thought.took = Some(now.saturating_duration_since(thought.started));
                slot.stale = true;
            }
        }
    }

    pub(crate) fn tool_mut(&mut self, id: &str) -> Option<&mut ToolCall> {
        self.slots
            .iter_mut()
            .rev()
            .find_map(|slot| match &mut slot.entry {
                Entry::Tool(call) if call.id == id => {
                    slot.stale = true;
                    Some(call)
                }
                _ => None,
            })
    }

    /// The latest call that has not ended: the one a question belongs to.
    pub(crate) fn open_tool_mut(&mut self) -> Option<&mut ToolCall> {
        self.slots
            .iter_mut()
            .rev()
            .find_map(|slot| match &mut slot.entry {
                Entry::Tool(call) if call.outcome.is_none() => {
                    slot.stale = true;
                    Some(call)
                }
                _ => None,
            })
    }

    fn remove(&mut self, index: usize) {
        self.slots.remove(index);
        if let Some(next) = self.slots.get(index) {
            let gap =
                index > 0 && !(self.slots[index - 1].entry.is_compact() && next.entry.is_compact());
            self.slots[index].gap = gap;
        }
    }

    /// Draws what changed since the last call.
    pub(crate) fn layout(&mut self, now: Instant) {
        let paint = self.paint;
        let mut total = 0;
        for slot in &mut self.slots {
            if slot.stale || slot.entry.is_ticking() {
                slot.lines = draw(&mut slot.entry, &paint, now);
                slot.stale = false;
            }
            total += usize::from(slot.gap) + slot.lines.len();
        }
        self.total = total;
    }

    /// Rows of the whole transcript as last laid out.
    pub(crate) fn total(&self) -> usize {
        self.total
    }

    /// `count` rows from row `top` on.
    pub(crate) fn rows(&self, top: usize, count: usize) -> Vec<Line<'static>> {
        let mut rows = Vec::with_capacity(count);
        let mut at = 0;
        for slot in &self.slots {
            let height = usize::from(slot.gap) + slot.lines.len();
            if at + height > top {
                let blank = slot.gap.then(Line::default);
                let skip = top.saturating_sub(at);
                rows.extend(
                    blank
                        .into_iter()
                        .chain(slot.lines.iter().cloned())
                        .skip(skip)
                        .take(count - rows.len()),
                );
                if rows.len() == count {
                    break;
                }
            }
            at += height;
        }
        rows
    }
}

fn draw(entry: &mut Entry, paint: &Paint, now: Instant) -> Vec<Line<'static>> {
    let look = paint.look();
    match entry {
        Entry::User(text) => user_lines(text, paint, &look),
        Entry::Answer(answer) => indented(answer.lines(paint), MARGIN),
        Entry::Thought(thought) => thought_lines(thought, paint, &look, now),
        Entry::Tool(call) => tool_lines(call, paint, &look),
        Entry::Status(status) => indented(status.render(&look).lines, MARGIN),
        Entry::Failure(block) => indented(block.render(&look).lines, MARGIN),
        Entry::Table(table) => indented(table.render(&look).lines, MARGIN),
        Entry::KeyValues(list) => indented(list.render(&look).lines, MARGIN),
        Entry::Diff(files) => indented(
            diff::render(
                files,
                &paint.content_caps(0),
                paint.mode,
                Gutter::LineNumbers,
            ),
            MARGIN,
        ),
        Entry::Output(text) => indented(
            block_rows(text, paint.content_width(), look.style(Role::Body)),
            MARGIN,
        ),
        Entry::Record(record) => layout::wrap_line(
            record,
            paint.content_width() + MARGIN,
            MARGIN,
            Breaks::Words,
        ),
    }
}

pub(crate) fn indented(lines: Vec<Line<'static>>, by: usize) -> Vec<Line<'static>> {
    lines
        .into_iter()
        .map(|mut line| {
            if !line.spans.is_empty() {
                line.spans.insert(0, Span::raw(" ".repeat(by)));
            }
            line
        })
        .collect()
}

/// `text` in its own columns: every row of it a row here, long ones
/// continued on the next with nothing dropped.
pub(crate) fn block_rows(text: &str, width: usize, style: Style) -> Vec<Line<'static>> {
    let text = text.strip_suffix('\n').unwrap_or(text);
    let mut rows = Vec::new();
    for row in text.split('\n') {
        let row = row.strip_suffix('\r').unwrap_or(row);
        let spans = [Span::styled(layout::visible(row, 0).into_owned(), style)];
        rows.extend(layout::wrap(&spans, width.max(1), Breaks::Anywhere));
    }
    rows
}

/// A row `inset` columns in, with `lead` before what `row` holds.
pub(crate) fn led(inset: usize, lead: Option<&Span<'static>>, row: Line<'static>) -> Line<'static> {
    let mut line = Line::from(vec![Span::raw(" ".repeat(inset))]);
    line.spans.extend(lead.cloned());
    line.spans.extend(row.spans);
    line
}

fn user_lines(text: &str, paint: &Paint, look: &Look) -> Vec<Line<'static>> {
    let hang = MARGIN + 2;
    let mut lines = Vec::new();
    for (index, piece) in text.split('\n').enumerate() {
        let lead = if index == 0 {
            vec![
                Span::raw(" ".repeat(MARGIN)),
                Span::styled(look.glyphs.user, look.style(Role::Accent)),
                Span::raw(" "),
            ]
        } else {
            vec![Span::raw(" ".repeat(hang))]
        };
        let mut line = Line::from(lead);
        line.spans.push(Span::raw(piece.to_owned()));
        lines.extend(layout::wrap_line(
            &line,
            paint.content_width() + MARGIN,
            hang,
            Breaks::Words,
        ));
    }
    lines
}

fn thought_lines(
    thought: &Thought,
    paint: &Paint,
    look: &Look,
    now: Instant,
) -> Vec<Line<'static>> {
    let dim = look.style(Role::Dim);
    let label = match thought.took {
        None => format!(
            "thinking{} {}",
            look.glyphs.ellipsis,
            units::clock(now.saturating_duration_since(thought.started))
        ),
        Some(took) => format!("thought for {}", units::clock(took)),
    };
    let mut lines = vec![Line::from(vec![
        Span::raw(" ".repeat(MARGIN)),
        Span::styled(label, dim),
    ])];
    let text = thought.text.trim();
    if paint.thinking && !text.is_empty() {
        for paragraph in text.split('\n') {
            let line = Line::from(vec![
                Span::raw(" ".repeat(MARGIN + 2)),
                Span::styled(paragraph.to_owned(), dim),
            ]);
            lines.extend(layout::wrap_line(
                &line,
                paint.content_width() + MARGIN,
                MARGIN + 2,
                Breaks::Words,
            ));
        }
    }
    lines
}

/// Whether the call did not do what it was for: the tool said so, or the
/// process it ran did with its exit status. The tool layer reports a
/// command that ran to its end as done whatever it returned.
fn failed(outcome: &ToolOutcome) -> bool {
    match outcome.status {
        ToolStatus::Error => true,
        ToolStatus::Ok => outcome.exit_code.is_some_and(|code| code != 0),
        ToolStatus::Denied | ToolStatus::Cancelled => false,
    }
}

fn tool_lines(call: &ToolCall, paint: &Paint, look: &Look) -> Vec<Line<'static>> {
    let dim = look.style(Role::Dim);
    let width = paint.content_width();
    let (glyph, glyph_style) = match &call.outcome {
        Some(outcome) if failed(outcome) => (look.glyphs.failure, look.style(Role::Danger)),
        None => (look.glyphs.tool, dim),
        Some(outcome) => match outcome.status {
            ToolStatus::Ok | ToolStatus::Error => (look.glyphs.tool, dim),
            ToolStatus::Denied => (look.glyphs.caution, look.style(Role::Caution)),
            ToolStatus::Cancelled => (look.glyphs.info, dim),
        },
    };
    let separator = format!(" {} ", look.glyphs.info);
    let right = call
        .outcome
        .as_ref()
        .and_then(|outcome| calls::summary(&call.name, outcome, &separator, look.glyphs))
        .unwrap_or_default();
    // The summary may take half the row; the call itself keeps the rest.
    let right = layout::truncate(
        &layout::one_line(Span::styled(right, dim)),
        width / 2,
        look.glyphs.ellipsis,
    );
    let right_width = layout::line_width(&right);
    let room = width.saturating_sub(right_width + if right_width > 0 { 2 } else { 0 });
    let left = Line::from(vec![
        Span::styled(glyph, glyph_style),
        Span::raw(" "),
        Span::styled(call.name.clone(), dim),
        Span::raw("  "),
        Span::styled(calls::subject(&call.name, &call.arguments), dim),
    ]);
    let mut head = layout::pad(
        layout::truncate(&layout::one_line(left), room, look.glyphs.ellipsis),
        width - right_width,
    );
    head.spans.extend(right.spans);
    let mut lines = indented(vec![head], MARGIN);

    for record in &call.records {
        lines.extend(layout::wrap_line(
            &indented(vec![record.clone()], MARGIN).remove(0),
            width + MARGIN,
            MARGIN + 2,
            Breaks::Words,
        ));
    }

    let inset = MARGIN + 2;
    if paint.tool_detail {
        let room = width.saturating_sub(2);
        if !call.arguments.trim().is_empty() {
            for row in block_rows(&pretty(&call.arguments), room, dim) {
                lines.push(led(inset, None, row));
            }
        }
        let output = match &call.outcome {
            Some(outcome) => outcome.text.as_str(),
            None => call.output.as_str(),
        };
        if !output.trim().is_empty() {
            let rule = Span::styled(format!("{} ", look.glyphs.vertical_rule), dim);
            for row in block_rows(output, room.saturating_sub(2), dim) {
                lines.push(led(inset, Some(&rule), row));
            }
        }
    } else if call.outcome.is_none() && !call.output.trim().is_empty() {
        let rows: Vec<&str> = call.output.trim_end().lines().collect();
        let first = rows.len().saturating_sub(LIVE_OUTPUT_ROWS);
        for row in &rows[first..] {
            let line = Line::from(vec![
                Span::raw(" ".repeat(inset)),
                Span::styled(layout::visible(row, 0).into_owned(), dim),
            ]);
            lines.push(layout::truncate(
                &line,
                width + MARGIN,
                look.glyphs.ellipsis,
            ));
        }
    }
    lines
}

/// JSON arguments spread over lines; text that is not JSON as it is.
pub(crate) fn pretty(arguments: &str) -> String {
    serde_json::from_str::<Value>(arguments)
        .ok()
        .and_then(|value| serde_json::to_string_pretty(&value).ok())
        .unwrap_or_else(|| arguments.to_owned())
}
