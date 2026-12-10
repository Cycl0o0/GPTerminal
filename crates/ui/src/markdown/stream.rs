//! Drawing a document while it is still being written.

use gpterminal_core::settings::ThemeMode;
use ratatui::text::{Line, Span};

use super::Canvas;
use super::document::{self, CodeMemory, Layout, Reading, References, Shape};
use crate::highlight::Highlighter;
use crate::layout;
use crate::style::Caps;

#[cfg(test)]
mod tests;

/// Draws markdown that arrives in pieces.
///
/// [`push`](Self::push) takes the next piece and returns the lines that are
/// now final: they will not change whatever comes next, so the caller
/// prints them once or appends them to what it keeps. [`tail`](Self::tail)
/// is the part still being written, drawn as it stands; the caller shows it
/// after the final lines and replaces it after every push.
/// [`finish`](Self::finish) makes the rest final.
///
/// The final lines of a whole stream are exactly what
/// [`render`](super::render) gives for the same text, however the text was
/// cut into pieces.
///
/// The tail is what can still change: the block being written and, until
/// the first line of that block is complete, the one before it, without
/// the lines of them that are final already. Inside lists and quotes that
/// is still a paragraph or two, and in a code block it is the one
/// unfinished line, which is drawn plain and gets its colours when it is
/// complete. A table is the exception. The width of its columns depends on
/// every row, so it stays in the tail, whole, until the text after it
/// begins. A table or a paragraph can therefore outgrow a screen; a caller
/// that cannot redraw more lines than its screen holds shows the end of
/// the tail.
///
/// The work a push takes grows with the block it adds to, counted from the
/// outermost level: a line of code at that level costs the same however
/// long its block is, while each piece of a list item, a quote or a table
/// has that item, quote or table read again.
///
/// To draw at another width, start a new stream and push the text again.
#[derive(Debug)]
pub struct MarkdownStream {
    canvas: Canvas,
    /// Source received whose lines are not all final yet. Its line endings
    /// are line feeds.
    pending: String,
    /// The last piece ended in a carriage return. That is a line ending by
    /// itself unless a line feed comes next, so it waits for the next
    /// piece.
    carriage_return: bool,
    /// The link definitions and unanswered references of the source that
    /// is no longer pending.
    references: References,
    memory: CodeMemory,
    /// Something has been made final, so the next block stands apart from
    /// it.
    started: bool,
    /// How many lines of the block `pending` begins with are final.
    shown: usize,
    state: State,
    tail: Vec<Line<'static>>,
}

#[derive(Debug)]
enum State {
    Blocks,
    /// `pending` begins with an item of a list whose earlier items are
    /// final. `spaced` says a blank line separates it from them, `number`
    /// which number it takes when the list is numbered.
    List {
        spaced: bool,
        number: Option<u64>,
    },
    /// `pending` continues a fenced code block whose earlier lines are
    /// final.
    Code(Fence),
}

impl MarkdownStream {
    pub fn new(caps: &Caps, mode: ThemeMode) -> MarkdownStream {
        MarkdownStream {
            canvas: Canvas::new(caps, mode),
            pending: String::new(),
            carriage_return: false,
            references: References::default(),
            memory: CodeMemory::default(),
            started: false,
            shown: 0,
            state: State::Blocks,
            tail: Vec::new(),
        }
    }

    /// Takes the next piece of the document and returns the lines that
    /// became final.
    pub fn push(&mut self, text: &str) -> Vec<Line<'static>> {
        let mut done = Vec::new();
        if text.is_empty() {
            return done;
        }
        let known = self.pending.len();
        if std::mem::take(&mut self.carriage_return) && !text.starts_with('\n') {
            self.pending.push('\n');
        }
        let text = match text.strip_suffix('\r') {
            Some(text) => {
                self.carriage_return = true;
                text
            }
            None => text,
        };
        self.pending.push_str(&super::line_feeds(text));
        // Only a complete line can end a block, so without one nothing new
        // is final and only the tail changes.
        let mut settle = self.pending[known..].contains('\n');
        loop {
            let switched = match self.state {
                State::Code(_) => self.read_code(&mut done),
                State::Blocks | State::List { .. } => self.read_blocks(settle, &mut done),
            };
            if !switched {
                break;
            }
            settle = true;
        }
        done
    }

    /// The lines of what is still being written.
    pub fn tail(&self) -> &[Line<'static>] {
        &self.tail
    }

    /// Ends the document: returns the lines of what was still being written
    /// and leaves the stream ready for a new document.
    pub fn finish(&mut self) -> Vec<Line<'static>> {
        // Nothing follows a carriage return that was waiting, so it was a
        // line ending.
        let mut done = match self.carriage_return {
            true => self.push("\n"),
            false => Vec::new(),
        };
        let rest = std::mem::take(&mut self.pending);
        match &mut self.state {
            State::Code(fence) => {
                if let Some(code) = document::fence_line(&fence.opening, &rest, false) {
                    done.extend(fence.rows(&self.canvas, &code, self.started));
                }
            }
            State::Blocks | State::List { .. } => {
                let reading = Reading {
                    canvas: &self.canvas,
                    references: &self.references,
                    memory: &mut self.memory,
                    resume: self.state.resume(),
                    live: false,
                };
                for block in document::lay_out(&rest, reading).blocks {
                    self.finish_block(block.lines, &mut done);
                }
            }
        }
        *self = MarkdownStream::new(&self.canvas.caps, self.canvas.mode);
        done
    }

    /// Makes the complete lines of an open code block final. Returns `true`
    /// when the block closed and what follows it is to be read as blocks.
    fn read_code(&mut self, done: &mut Vec<Line<'static>>) -> bool {
        let State::Code(fence) = &mut self.state else {
            return false;
        };
        while let Some(end) = self.pending.find('\n') {
            let code = document::fence_line(&fence.opening, &self.pending[..end], true);
            self.pending.drain(..=end);
            let Some(code) = code else {
                self.state = State::Blocks;
                return true;
            };
            done.extend(fence.rows(&self.canvas, &code, self.started));
            self.started = true;
        }
        // Backticks at the start of a line are more likely the closing
        // fence on its way in than code, and are held back until that is
        // known. The unfinished line is drawn plain: it would go through
        // the grammar again with every piece, and some grammars take
        // milliseconds over a single line.
        self.tail = if fence.may_close(&self.pending) {
            Vec::new()
        } else {
            match document::fence_line(&fence.opening, &self.pending, false) {
                Some(code) => {
                    let plain = Span::raw(layout::visible(&code, 0).into_owned());
                    fence.placed(&self.canvas, &[plain], self.started)
                }
                None => Vec::new(),
            }
        };
        false
    }

    /// Makes final what complete lines have settled, when `settle` says a
    /// line was completed, then draws the rest as the tail. Returns `true`
    /// when it stopped inside a fenced code block, whose lines are read one
    /// by one.
    fn read_blocks(&mut self, settle: bool, done: &mut Vec<Line<'static>>) -> bool {
        let complete = self.pending.rfind('\n').map_or(0, |at| at + 1);
        if settle && complete > 0 {
            let source = &self.pending[..complete];
            let reading = Reading {
                canvas: &self.canvas,
                references: &self.references,
                memory: &mut self.memory,
                resume: self.state.resume(),
                live: false,
            };
            let Layout { mut blocks, found } = document::lay_out(source, reading);
            if let Some(last) = blocks.pop() {
                let first_line = line_start(source, last.start);
                let fence = match &last.shape {
                    Shape::Fence(language) => {
                        let opening = source[first_line..].lines().next().unwrap_or_default();
                        Some(Fence::open(opening, language, &self.canvas))
                    }
                    Shape::List(_) | Shape::Other => None,
                };
                // A list with several items is taken up again from its
                // last one.
                let item = match &last.shape {
                    Shape::List(items) if items.len() > 1 => items.last(),
                    _ => None,
                };
                let consumed = match (&fence, item) {
                    (Some(fence), _) => first_line + fence.opening.len() + 1,
                    (None, Some(item)) => line_start(source, item.start),
                    (None, None) => {
                        let before = blocks.last().map_or(0, |block| block.end);
                        paragraph_start(source, first_line, before)
                    }
                };
                for block in blocks {
                    self.finish_block(block.lines, done);
                }
                if let Some(fence) = fence {
                    self.state = State::Code(fence);
                } else {
                    self.show(&last.lines, last.settled, done);
                    if let Some(item) = item {
                        self.state = State::List {
                            spaced: item.spaced,
                            number: item.number,
                        };
                        self.shown = last.settled.saturating_sub(item.row);
                    }
                }
                self.references.absorb(&found, consumed);
                if consumed > 0 {
                    self.pending.drain(..consumed);
                    self.memory.clear();
                }
                if matches!(self.state, State::Code(_)) {
                    return true;
                }
            }
        }
        // What a line still being written defines or leaves unresolved is
        // not remembered: the layout is used for its lines alone.
        let reading = Reading {
            canvas: &self.canvas,
            references: &self.references,
            memory: &mut self.memory,
            resume: self.state.resume(),
            live: true,
        };
        let blocks = document::lay_out(&self.pending, reading).blocks;
        let mut tail = Vec::new();
        let mut apart = self.shown == 0 && self.gap_due();
        for (index, block) in blocks.into_iter().enumerate() {
            let shown = if index == 0 { self.shown } else { 0 };
            if block.lines.len() > shown {
                if apart {
                    tail.push(Line::default());
                }
                tail.extend(block.lines.into_iter().skip(shown));
                apart = true;
            }
            apart |= shown > 0;
        }
        self.tail = tail;
        false
    }

    /// Whether a blank line goes before the block `pending` begins with.
    fn gap_due(&self) -> bool {
        match self.state {
            State::List { spaced, .. } => spaced,
            State::Blocks | State::Code(_) => self.started,
        }
    }

    /// Makes final the lines up to `end` of the block `pending` begins
    /// with, which is still open.
    fn show(&mut self, lines: &[Line<'static>], end: usize, done: &mut Vec<Line<'static>>) {
        if end <= self.shown {
            return;
        }
        if self.shown == 0 && self.gap_due() {
            done.push(Line::default());
        }
        done.extend(lines[self.shown..end].iter().cloned());
        self.shown = end;
        self.started = true;
    }

    /// Makes final what is left to show of a block that has ended. A block
    /// that draws nothing leaves no trace, not even the blank line before
    /// it.
    fn finish_block(&mut self, lines: Vec<Line<'static>>, done: &mut Vec<Line<'static>>) {
        let shown = std::mem::take(&mut self.shown);
        if lines.len() > shown {
            if shown == 0 && self.gap_due() {
                done.push(Line::default());
            }
            done.extend(lines.into_iter().skip(shown));
            self.started = true;
        }
        self.state = State::Blocks;
    }
}

impl State {
    /// The number the first item of the pending source takes when it
    /// continues a numbered list.
    fn resume(&self) -> Option<u64> {
        match self {
            State::List { number, .. } => *number,
            State::Blocks | State::Code(_) => None,
        }
    }
}

fn line_start(source: &str, offset: usize) -> usize {
    source[..offset].rfind('\n').map_or(0, |at| at + 1)
}

/// Where to take up the source again so that the block whose first line
/// begins at `first_line` is read as it was read here. Lines right above
/// it that belong to no block, back to `floor` where the block before it
/// ends, were read as the beginning of its paragraph and go with it: a
/// second definition of a label is such a line, and what follows a
/// definition without a blank line is not read the way it would be on its
/// own.
fn paragraph_start(source: &str, first_line: usize, floor: usize) -> usize {
    let mut start = first_line;
    while start > floor {
        let above = line_start(source, start - 1);
        if above < floor || source[above..start].trim().is_empty() {
            break;
        }
        start = above;
    }
    start
}

/// An open fenced code block at the outermost level, whose lines are made
/// final one by one as they are completed.
#[derive(Debug)]
struct Fence {
    /// The line that opened the block, which is all the parser needs to
    /// read a line of it.
    opening: String,
    marker: char,
    highlighter: Highlighter,
    /// A line of the block has been drawn. Until then the block has no
    /// place in the document: a fence that closes at once draws nothing.
    begun: bool,
}

impl Fence {
    fn open(opening: &str, language: &str, canvas: &Canvas) -> Fence {
        Fence {
            opening: opening.to_owned(),
            marker: opening.trim_start().chars().next().unwrap_or('`'),
            highlighter: Highlighter::new(language, canvas.theme),
            begun: false,
        }
    }

    /// Whether an unfinished line can still turn into the closing fence.
    fn may_close(&self, partial: &str) -> bool {
        let fence = partial.trim_start_matches(' ');
        partial.len() - fence.len() <= 3 && fence.chars().all(|c| c == self.marker)
    }

    /// Draws the next line of code. The block's first line comes after a
    /// blank line when `apart` says something stands before the block.
    fn rows(&mut self, canvas: &Canvas, code: &str, apart: bool) -> Vec<Line<'static>> {
        let styled = self.highlighter.line(code);
        let rows = self.placed(canvas, &styled, apart);
        self.begun = true;
        rows
    }

    /// The rows of a line of code where the block's next line goes.
    fn placed(&self, canvas: &Canvas, code: &[Span<'static>], apart: bool) -> Vec<Line<'static>> {
        let mut rows = Vec::new();
        if apart && !self.begun {
            rows.push(Line::default());
        }
        rows.extend(document::code_rows(canvas, code, 0));
        rows
    }
}
