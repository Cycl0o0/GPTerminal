//! Lays out the blocks of a parsed document.

use std::collections::{HashMap, HashSet};
use std::iter::Peekable;
use std::ops::Range;

use pulldown_cmark::{
    Alignment, BrokenLink, CodeBlockKind, CowStr, Event, HeadingLevel, LinkType, Options, Parser,
    Tag, TagEnd,
};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::{Canvas, table};
use crate::highlight::Highlighter;
use crate::layout::{self, Breaks};
use crate::style::Role;

/// One block of the document's outermost level.
pub(super) struct Block {
    /// Where the block begins in the source, and where it ends.
    pub start: usize,
    pub end: usize,
    pub lines: Vec<Line<'static>>,
    /// How many of `lines`, from the first, stay as they are whatever text
    /// is added to the source.
    pub settled: usize,
    pub shape: Shape,
}

pub(super) enum Shape {
    /// A fenced code block in the language named.
    Fence(String),
    List(Vec<ItemRows>),
    Other,
}

/// Where one item of an outermost list lies, in the source and in the
/// list's lines.
pub(super) struct ItemRows {
    pub start: usize,
    pub end: usize,
    /// The number drawn before the item, when the list is numbered.
    pub number: Option<u64>,
    /// A blank line separates the item from the one before it.
    pub spaced: bool,
    /// Index of the item's first line, after that blank line.
    pub row: usize,
}

/// What links by reference are resolved against, kept from the source that
/// came before the one being read.
///
/// A reference such as `[text][label]` takes its address from a definition
/// written before it, never from one that follows: a document must draw
/// the same whether it is read whole or as it arrives, and a block drawn
/// while the text was arriving could not know what was still to come. A
/// definition that arrives after a link used its label is drawn as a line
/// of its own instead, so the address is shown either way.
#[derive(Debug, Default)]
pub(super) struct References {
    /// Destinations by label.
    defined: HashMap<String, String>,
    /// Labels that a link used and no definition has followed yet.
    awaited: HashSet<String>,
}

impl References {
    /// Takes in what was found before `end` in a source that has been laid
    /// out.
    pub(super) fn absorb(&mut self, found: &Found, end: usize) {
        self.awaited.extend(
            found
                .unresolved
                .iter()
                .filter(|(at, _)| *at < end)
                .map(|(_, label)| label.clone()),
        );
        for definition in found.definitions.iter().filter(|d| d.start < end) {
            // The first definition of a label is the one that counts, and
            // only that one answers the links waiting for it.
            self.awaited.remove(&definition.label);
            self.defined
                .entry(definition.label.clone())
                .or_insert_with(|| definition.destination.clone());
        }
    }
}

/// The link definitions of a source and the links in it that none resolves.
pub(super) struct Found {
    definitions: Vec<Definition>,
    /// Where each such link begins, and its label.
    unresolved: Vec<(usize, String)>,
}

struct Definition {
    start: usize,
    end: usize,
    label: String,
    /// The label as it was written.
    name: String,
    destination: String,
}

/// Lines of code already highlighted and placed, kept from one layout of a
/// source to the next layout of the same source with more text at its end.
/// Without it every line of a code block that is still being written would
/// go through its grammar again for each piece of text that arrives.
#[derive(Debug, Default)]
pub(super) struct CodeMemory {
    /// By where the code block begins in the source.
    blocks: HashMap<usize, RememberedCode>,
}

#[derive(Debug)]
struct RememberedCode {
    language: String,
    indent: usize,
    /// The block's complete lines and the rows each one takes.
    lines: Vec<(String, Vec<Line<'static>>)>,
    /// The grammar as those lines left it.
    highlighter: Highlighter,
}

impl CodeMemory {
    /// Forgets everything: the source it was filled from has changed at
    /// its start.
    pub(super) fn clear(&mut self) {
        self.blocks.clear();
    }

    /// The rows of each of `lines`, the lines of the code block that
    /// begins at `start` in the source and `indent` columns in.
    /// `unfinished` says the last of them has no line ending yet. While the
    /// document is `live` that line is still being written and is left
    /// plain: it changes with every piece, and gets its colours once it is
    /// complete.
    fn rows(
        &mut self,
        (start, indent): (usize, usize),
        language: &str,
        lines: &[&str],
        unfinished: bool,
        live: bool,
        canvas: &Canvas,
    ) -> Vec<Vec<Line<'static>>> {
        let fresh = || RememberedCode {
            language: language.to_owned(),
            indent,
            lines: Vec::new(),
            highlighter: Highlighter::new(language, canvas.theme),
        };
        let complete = lines.len() - usize::from(unfinished);
        let code = self.blocks.entry(start).or_insert_with(fresh);
        let grown = code.language == language
            && code.indent == indent
            && code.lines.len() <= complete
            && code
                .lines
                .iter()
                .zip(lines)
                .all(|((known, _), line)| known == line);
        if !grown {
            *code = fresh();
        }
        for line in &lines[code.lines.len()..complete] {
            let styled = code.highlighter.line(line);
            let rows = code_rows(canvas, &styled, indent);
            code.lines.push(((*line).to_owned(), rows));
        }
        let mut rows: Vec<_> = code.lines.iter().map(|(_, rows)| rows.clone()).collect();
        if let Some(last) = lines.get(complete) {
            let styled = match live {
                true => vec![Span::raw(layout::visible(last, 0).into_owned())],
                false => code.highlighter.clone().line(last),
            };
            rows.push(code_rows(canvas, &styled, indent));
        }
        rows
    }
}

/// What a source is laid out with.
pub(super) struct Reading<'a> {
    pub canvas: &'a Canvas,
    pub references: &'a References,
    pub memory: &'a mut CodeMemory,
    /// For a source that begins in the middle of a numbered list: the
    /// number its first item takes, counted on from the items before it.
    pub resume: Option<u64>,
    /// More text is still to come after the end of the source.
    pub live: bool,
}

pub(super) struct Layout {
    pub blocks: Vec<Block>,
    pub found: Found,
}

/// The outermost blocks of `source`, each laid out. A block may draw
/// nothing, as a code block without code does. Link definitions that stand
/// between blocks are blocks too, which draw nothing unless a link was
/// waiting for them.
///
/// `source` has line feeds for line endings and nothing else.
pub(super) fn lay_out(source: &str, reading: Reading<'_>) -> Layout {
    let Reading {
        canvas,
        references,
        memory,
        resume,
        live,
    } = reading;
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut unresolved = Vec::new();
    // Called for a reference no definition in `source` resolves.
    let earlier = |link: BrokenLink<'_>| {
        let label = label(&link.reference);
        match references.defined.get(&label) {
            Some(destination) => Some((CowStr::from(destination.clone()), CowStr::from(""))),
            None => {
                unresolved.push((link.span.start, label));
                None
            }
        }
    };
    let parser = Parser::new_with_broken_link_callback(source, options, Some(earlier));
    let mut definitions: Vec<Definition> = parser
        .reference_definitions()
        .iter()
        .map(|(name, definition)| Definition {
            start: definition.span.start,
            end: definition.span.end,
            label: label(name),
            name: name.split_whitespace().collect::<Vec<_>>().join(" "),
            destination: definition.dest.to_string(),
        })
        .collect();
    definitions.sort_by_key(|definition| definition.start);
    let events: Vec<_> = parser.into_offset_iter().collect();
    let mut walker = Walker {
        canvas,
        source,
        events: events.into_iter().peekable(),
        references,
        definitions,
        passed: 0,
        unresolved,
        memory,
        live,
    };
    let blocks = walker.outermost(resume);
    Layout {
        blocks,
        found: Found {
            definitions: walker.definitions,
            unresolved: walker.unresolved,
        },
    }
}

/// How the parser reads `line` as the next line of the fenced code block
/// that the line `opening` opened: the code on it, or `None` when it closes
/// the block. A line that is not `complete` is the last of its document,
/// and `None` then also says that it draws nothing.
///
/// Asking the parser, rather than reading the fence here, is what keeps a
/// block drawn line by line the same as one drawn whole.
pub(super) fn fence_line(opening: &str, line: &str, complete: bool) -> Option<String> {
    // After a line that closes the block, this is a paragraph and not code.
    const PROBE: &str = "x\n";
    let source = match complete {
        true => format!("{opening}\n{line}\n{PROBE}"),
        false => format!("{opening}\n{line}"),
    };
    let mut code = String::new();
    for event in Parser::new(&source) {
        match event {
            Event::Text(text) => code.push_str(&text),
            Event::End(TagEnd::CodeBlock) => break,
            _ => {}
        }
    }
    match complete {
        true => {
            let line = code.strip_suffix(PROBE)?;
            Some(line.strip_suffix('\n').unwrap_or(line).to_owned())
        }
        false => (!code.is_empty()).then_some(code),
    }
}

/// Labels match whatever their case and spacing.
fn label(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// The language of a fence's info string: its first word.
fn fence_language(info: &str) -> &str {
    info.split(|c: char| c.is_whitespace() || c == ',')
        .next()
        .unwrap_or_default()
}

/// One line of a code block, already highlighted, as the rows it takes
/// behind the block's rule.
pub(super) fn code_rows(
    canvas: &Canvas,
    line: &[Span<'static>],
    indent: usize,
) -> Vec<Line<'static>> {
    let rule = format!("{} ", canvas.glyphs.vertical_rule);
    let room = canvas.full(indent + layout::width(&rule));
    let mut rows = layout::wrap(line, room, Breaks::Anywhere);
    // Spaces that end a row of code show nothing, and a document's lines
    // are promised not to end in blanks.
    for row in &mut rows {
        while let Some(last) = row.spans.last_mut() {
            let kept = last.content.trim_end_matches(' ').len();
            if kept > 0 {
                last.content.to_mut().truncate(kept);
                break;
            }
            row.spans.pop();
        }
    }
    lead(rows, &rule, &rule, canvas.theme.style(Role::Dim))
}

/// Puts `first` before the first line and `rest` before the others. A line
/// with nothing on it gets its lead without the spaces that end it.
fn lead(lines: Vec<Line<'static>>, first: &str, rest: &str, style: Style) -> Vec<Line<'static>> {
    lines
        .into_iter()
        .enumerate()
        .map(|(index, mut line)| {
            let lead = if index == 0 { first } else { rest };
            let lead = if line.spans.is_empty() {
                lead.trim_end()
            } else {
                lead
            };
            if !lead.is_empty() {
                line.spans.insert(0, Span::styled(lead.to_owned(), style));
            }
            line
        })
        .collect()
}

/// Whether the line before the one that holds `offset` is blank. Inside a
/// block quote a blank line still carries the quote's `>`.
fn blank_line_before(source: &str, offset: usize) -> bool {
    let Some(line_start) = source[..offset].rfind('\n') else {
        return false;
    };
    source[..line_start]
        .rsplit('\n')
        .next()
        .is_some_and(|line| line.chars().all(|c| matches!(c, ' ' | '\t' | '>')))
}

/// Whether a blank line lies somewhere between `from` and `to`, which is
/// what parts one paragraph from the next.
fn blank_line_between(source: &str, from: usize, to: usize) -> bool {
    // The first piece ends the line `from` is on and the last begins the
    // line `to` is on; whole lines are the ones in between.
    let lines: Vec<&str> = source[from..to].split('\n').collect();
    lines
        .get(1..lines.len().saturating_sub(1))
        .unwrap_or_default()
        .iter()
        .any(|line| line.chars().all(|c| matches!(c, ' ' | '\t' | '>')))
}

fn is_inline(tag: &Tag<'_>) -> bool {
    matches!(
        tag,
        Tag::Emphasis
            | Tag::Strong
            | Tag::Strikethrough
            | Tag::Superscript
            | Tag::Subscript
            | Tag::Link { .. }
            | Tag::Image { .. }
    )
}

fn is_line_break(html: &str) -> bool {
    let tag: String = html
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    tag == "<br>" || tag == "<br/>"
}

/// When blocks that follow one another are set apart by a blank line.
#[derive(Clone, Copy, PartialEq)]
enum Spacing {
    Always,
    /// Only where the source has one. A list is as tight or as loose as it
    /// was written, item by item, which also means an item can be drawn
    /// before the rest of its list has arrived.
    AsWritten,
}

/// A quote or a list item is drawn as such only while its text keeps this
/// many columns. Deeper in, its words are set as one plain paragraph where
/// it would have stood, with no further rule or marker: indentation must
/// never push text past the edge of the stream. Nesting is walked by
/// recursion, and this is also what stops a line of thousands of `>` from
/// exhausting the stack.
const NARROWEST_NESTED_TEXT: usize = 8;

/// Laid-out lines, and how many of them, from the first, no text added to
/// the source can change.
///
/// Markdown is read line by line and a complete line only ever adds to the
/// last block of each container, or closes it. So whatever stands before
/// the block that is open last, at every depth, is settled, and that is
/// what lets a long list item or quote be shown for good piece by piece
/// instead of being held back until it ends.
#[derive(Default)]
struct Rows {
    lines: Vec<Line<'static>>,
    settled: usize,
}

impl Rows {
    /// A block that may still change as a whole, as a paragraph does when
    /// a line under it turns it into a heading or a table.
    fn open(lines: Vec<Line<'static>>) -> Rows {
        Rows { lines, settled: 0 }
    }

    /// Text that is drawn line by line as it was written: code, raw HTML,
    /// link definitions. A complete line of it is never drawn differently.
    /// `unfinished` says the last line is still being written.
    fn of_lines(lines: impl IntoIterator<Item = Vec<Line<'static>>>, unfinished: bool) -> Rows {
        let mut rows = Rows::default();
        let mut last = 0;
        for line in lines {
            last = rows.lines.len();
            rows.lines.extend(line);
        }
        rows.settled = if unfinished { last } else { rows.lines.len() };
        rows
    }

    /// Adds the block that follows these, after a blank line when `apart`.
    /// That it has begun is what settles everything before it.
    fn follow(&mut self, next: Rows, apart: bool) {
        let before = self.lines.len();
        if next.lines.is_empty() {
            self.settled = before;
            return;
        }
        if apart && before > 0 {
            self.lines.push(Line::default());
        }
        self.settled = match next.settled {
            0 => before,
            settled => self.lines.len() + settled,
        };
        self.lines.extend(next.lines);
    }

    fn led(self, first: &str, rest: &str, style: Style) -> Rows {
        Rows {
            lines: lead(self.lines, first, rest, style),
            settled: self.settled,
        }
    }
}

/// A link or image that has been opened and not yet closed.
enum OpenLink {
    /// Where its text begins among the spans, and where it leads.
    Leads { text: usize, to: String },
    /// A reference whose definition has not been written yet, shown as it
    /// stands in the source, which ends at `end`.
    AsWritten { end: usize },
}

struct Walker<'a> {
    canvas: &'a Canvas,
    source: &'a str,
    events: Peekable<std::vec::IntoIter<(Event<'a>, Range<usize>)>>,
    references: &'a References,
    /// The definitions in the source, in the order they are written.
    definitions: Vec<Definition>,
    /// How many of them the walk has gone past.
    passed: usize,
    /// Where a link begins that nothing written before it resolves, and
    /// its label.
    unresolved: Vec<(usize, String)>,
    memory: &'a mut CodeMemory,
    live: bool,
}

impl Walker<'_> {
    fn outermost(&mut self, resume: Option<u64>) -> Vec<Block> {
        enum Opens {
            List(Option<u64>),
            Fence(String),
            Other,
        }
        let mut blocks = Vec::new();
        while let Some((event, range)) = self.events.peek() {
            let (start, mut end) = (range.start, range.end);
            let opens = match event {
                Event::Start(Tag::List(first)) => Opens::List(*first),
                Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info))) => {
                    Opens::Fence(fence_language(info).to_owned())
                }
                _ => Opens::Other,
            };
            let mut defined = self.definitions_before(start, 0);
            let (rows, shape) = match opens {
                Opens::List(first) => {
                    let first = match (first, resume) {
                        (Some(_), Some(number)) if blocks.is_empty() => Some(number),
                        _ => first,
                    };
                    self.events.next();
                    let mut items = Vec::new();
                    let rows = self.list(first, 0, Some(&mut items));
                    // The parser lets a list reach over what follows it; an
                    // item ends where it ends.
                    end = items.last().map_or(end, |item: &ItemRows| item.end);
                    (rows, Shape::List(items))
                }
                Opens::Fence(language) => (self.block(0), Shape::Fence(language)),
                Opens::Other => (self.block(0), Shape::Other),
            };
            // A definition opens a paragraph, and what follows it without
            // a blank line was read as the rest of that paragraph: indented
            // text there is not code, for one. The two stay one block, so
            // that they are never read apart.
            let opening = defined.pop_if(|run| !blank_line_between(self.source, run.end, start));
            blocks.extend(defined.into_iter().map(Block::from));
            blocks.push(match opening {
                Some(opening) => {
                    let mut lines = opening.lines;
                    let settled = lines.len() + rows.settled;
                    lines.extend(rows.lines);
                    Block {
                        start: opening.start,
                        end,
                        lines,
                        settled,
                        shape: Shape::Other,
                    }
                }
                None => Block {
                    start,
                    end,
                    lines: rows.lines,
                    settled: rows.settled,
                    shape,
                },
            });
        }
        let trailing = self.definitions_before(usize::MAX, 0);
        blocks.extend(trailing.into_iter().map(Block::from));
        blocks
    }

    /// The definitions written before `offset` that the walk has not gone
    /// past yet, in runs that no blank line parts. One that a link was
    /// waiting for is drawn; the others take no room, since the links after
    /// them show where they lead.
    fn definitions_before(&mut self, offset: usize, indent: usize) -> Vec<Defined> {
        let from = self.passed;
        while self
            .definitions
            .get(self.passed)
            .is_some_and(|definition| definition.start < offset)
        {
            self.passed += 1;
        }
        let dim = self.canvas.theme.style(Role::Dim);
        let mut runs: Vec<Defined> = Vec::new();
        for definition in &self.definitions[from..self.passed] {
            let awaited = self.references.awaited.contains(&definition.label)
                || self
                    .unresolved
                    .iter()
                    .any(|(at, label)| *at < definition.start && *label == definition.label);
            let lines = match awaited {
                true => {
                    let text = format!("[{}]: {}", definition.name, definition.destination);
                    let text = Span::styled(layout::visible(&text, 0).into_owned(), dim);
                    layout::wrap(&[text], self.canvas.prose(indent), Breaks::Words)
                }
                false => Vec::new(),
            };
            match runs.last_mut() {
                Some(run) if !blank_line_between(self.source, run.end, definition.start) => {
                    run.end = definition.end;
                    run.lines.extend(lines);
                }
                _ => runs.push(Defined {
                    start: definition.start,
                    end: definition.end,
                    lines,
                }),
            }
        }
        runs
    }

    /// Where the reference `id`, used at `at`, leads: to the first
    /// definition of it written before that point.
    fn destination(&self, id: &str, at: usize) -> Option<String> {
        let label = label(id);
        self.references.defined.get(&label).cloned().or_else(|| {
            self.definitions
                .iter()
                .find(|definition| definition.label == label && definition.start < at)
                .map(|definition| definition.destination.clone())
        })
    }

    fn cramped(&self, indent: usize) -> bool {
        self.canvas.prose(indent) < NARROWEST_NESTED_TEXT
    }

    /// What is left of a container, up to and including its end tag, as
    /// one paragraph of its words.
    fn flattened(&mut self, indent: usize) -> Rows {
        enum Next {
            Literal,
            Opens,
            Closes,
            Rule,
            Text,
        }
        let mut words: Vec<Span<'static>> = Vec::new();
        let mut open = 0_usize;
        let mut end = 0;
        while let Some((event, range)) = self.events.peek() {
            end = range.end;
            let next = match event {
                Event::Start(Tag::CodeBlock(_) | Tag::HtmlBlock) => Next::Literal,
                Event::Start(tag) if !is_inline(tag) => Next::Opens,
                Event::End(_) => Next::Closes,
                Event::Rule => Next::Rule,
                _ => Next::Text,
            };
            let piece = match next {
                Next::Literal => {
                    self.events.next();
                    let mut text = String::new();
                    while let Some((Event::Text(piece) | Event::Html(piece), _)) =
                        self.events.next()
                    {
                        text.push_str(&piece);
                    }
                    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
                    vec![Span::raw(layout::visible(&text, 0).into_owned())]
                }
                Next::Opens => {
                    open += 1;
                    self.events.next();
                    continue;
                }
                Next::Closes => {
                    self.events.next();
                    if open == 0 {
                        break;
                    }
                    open -= 1;
                    continue;
                }
                Next::Rule => {
                    self.events.next();
                    continue;
                }
                Next::Text => self.inline(Style::new()),
            };
            if piece.iter().any(|span| !span.content.trim().is_empty()) {
                if !words.is_empty() {
                    words.push(Span::raw(" "));
                }
                words.extend(piece);
            }
        }
        let mut lines = match words.is_empty() {
            true => Vec::new(),
            false => layout::wrap(&words, self.canvas.prose(indent), Breaks::Words),
        };
        // The container's definitions were not placed among its blocks, so
        // the ones a link was waiting for go under its words.
        for defined in self.definitions_before(end, indent) {
            lines.extend(defined.lines);
        }
        Rows::open(lines)
    }

    /// The blocks inside a container, up to and including its end tag.
    fn children(&mut self, indent: usize, spacing: Spacing) -> Rows {
        let mut rows = Rows::default();
        while let Some((event, range)) = self.events.peek() {
            let closes = matches!(event, Event::End(_));
            let start = if closes { range.end } else { range.start };
            let apart = |source: &str, at: usize| {
                spacing == Spacing::Always || blank_line_before(source, at)
            };
            for defined in self.definitions_before(start, indent) {
                let apart = apart(self.source, defined.start);
                rows.follow(Rows::of_lines([defined.lines], false), apart);
            }
            if closes {
                self.events.next();
                break;
            }
            let block = self.block(indent);
            rows.follow(block, apart(self.source, start));
        }
        rows
    }

    /// The next block, which starts `indent` columns in. Text that stands
    /// directly in a tight list item is a paragraph without tags.
    fn block(&mut self, indent: usize) -> Rows {
        let theme = self.canvas.theme;
        let bare_text = match self.events.peek() {
            None => return Rows::default(),
            Some((Event::Start(tag), _)) => is_inline(tag),
            Some((Event::End(_) | Event::Rule, _)) => false,
            Some(_) => true,
        };
        if bare_text {
            let text = self.inline(Style::new());
            return self.prose(&text, indent);
        }
        let Some((event, range)) = self.events.next() else {
            return Rows::default();
        };
        match event {
            Event::Start(Tag::Paragraph) => {
                let text = self.inline(Style::new());
                self.events.next();
                self.prose(&text, indent)
            }
            Event::Start(Tag::Heading { level, .. }) => {
                let mut style = theme.style(Role::Heading);
                if level == HeadingLevel::H1 {
                    style = style.patch(theme.style(Role::Accent));
                }
                let text = self.inline(style);
                self.events.next();
                self.prose(&text, indent)
            }
            Event::Start(Tag::BlockQuote(_)) => {
                let rule = format!("{} ", self.canvas.glyphs.vertical_rule);
                let width = layout::width(&rule);
                if self.cramped(indent + width) {
                    return self.flattened(indent);
                }
                self.children(indent + width, Spacing::Always).led(
                    &rule,
                    &rule,
                    theme.style(Role::Dim),
                )
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                let language = match &kind {
                    CodeBlockKind::Fenced(info) => fence_language(info),
                    CodeBlockKind::Indented => "",
                };
                let mut code = String::new();
                while let Some((Event::Text(text), _)) = self.events.next() {
                    code.push_str(&text);
                }
                let lines: Vec<&str> = code.lines().collect();
                let unfinished = !code.is_empty() && !code.ends_with('\n');
                let rows = self.memory.rows(
                    (range.start, indent),
                    language,
                    &lines,
                    unfinished,
                    self.live,
                    self.canvas,
                );
                Rows::of_lines(rows, unfinished)
            }
            Event::Start(Tag::List(first)) => self.list(first, indent, None),
            Event::Start(Tag::Table(alignments)) => Rows::open(self.table(&alignments, indent)),
            Event::Start(Tag::HtmlBlock) => {
                let mut html = String::new();
                while let Some((Event::Html(text) | Event::Text(text), _)) = self.events.next() {
                    html.push_str(&text);
                }
                let unfinished = !html.is_empty() && !html.ends_with('\n');
                let rows = html.lines().map(|line| {
                    let line = Span::raw(layout::visible(line, 0).into_owned());
                    layout::wrap(&[line], self.canvas.prose(indent), Breaks::Words)
                });
                Rows::of_lines(rows, unfinished)
            }
            Event::Rule => {
                let rule = self
                    .canvas
                    .glyphs
                    .horizontal_rule
                    .repeat(self.canvas.prose(indent).max(1));
                Rows::open(vec![Span::styled(rule, theme.style(Role::Dim)).into()])
            }
            // Containers of extensions that are not switched on; should one
            // appear its words are still shown.
            Event::Start(_) => self.flattened(indent),
            _ => Rows::default(),
        }
    }

    /// Wrapped text. Text with nothing to show, such as a heading that is
    /// only its `#`, takes no line at all.
    fn prose(&self, text: &[Span<'static>], indent: usize) -> Rows {
        if text.iter().all(|span| span.content.trim().is_empty()) {
            return Rows::default();
        }
        Rows::open(layout::wrap(text, self.canvas.prose(indent), Breaks::Words))
    }

    /// The items of a list, up to and including its end tag.
    fn list(
        &mut self,
        first_number: Option<u64>,
        indent: usize,
        mut items: Option<&mut Vec<ItemRows>>,
    ) -> Rows {
        let dim = self.canvas.theme.style(Role::Dim);
        let mut rows = Rows::default();
        let mut number = first_number;
        while let Some((Event::Start(Tag::Item), range)) = self.events.next() {
            let drawn = number;
            let marker = match number {
                Some(n) => format!("{n}. "),
                None => format!("{} ", self.canvas.glyphs.bullet),
            };
            number = number.map(|n| n.saturating_add(1));
            let width = layout::width(&marker);
            let item = if self.cramped(indent + width) {
                self.flattened(indent)
            } else {
                let mut item = self.children(indent + width, Spacing::AsWritten);
                if item.lines.is_empty() {
                    item.lines.push(Line::default());
                }
                item.led(&marker, &" ".repeat(width), dim)
            };
            let spaced = !rows.lines.is_empty() && blank_line_before(self.source, range.start);
            if let Some(items) = items.as_mut() {
                items.push(ItemRows {
                    start: range.start,
                    end: range.end,
                    number: drawn,
                    spaced,
                    row: rows.lines.len() + usize::from(spaced),
                });
            }
            rows.follow(item, spaced);
        }
        rows
    }

    fn table(&mut self, alignments: &[Alignment], indent: usize) -> Vec<Line<'static>> {
        let mut header = Vec::new();
        let mut rows = Vec::new();
        while let Some((event, _)) = self.events.next() {
            match event {
                Event::Start(Tag::TableHead) => {
                    header = self.cells(self.canvas.theme.style(Role::Strong));
                }
                Event::Start(Tag::TableRow) => rows.push(self.cells(Style::new())),
                _ => break,
            }
        }
        table::render(&header, &rows, alignments, self.canvas.full(indent))
    }

    /// The cells of a table row, up to and including the row's end tag.
    fn cells(&mut self, style: Style) -> Vec<table::Cell> {
        let mut cells = Vec::new();
        while let Some((Event::Start(Tag::TableCell), _)) = self.events.next() {
            cells.push(self.inline(style));
            self.events.next();
        }
        cells
    }

    /// Styled text up to, and not including, the end of the block it is in
    /// or the start of the next block. A span holding a line feed is a hard
    /// line break.
    fn inline(&mut self, base: Style) -> Vec<Span<'static>> {
        let theme = self.canvas.theme;
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut styles = vec![base];
        let mut links: Vec<OpenLink> = Vec::new();
        // Where the source has been read up to.
        let mut read = 0;
        while let Some((event, range)) = self.events.peek().cloned() {
            let style = styles.last().copied().unwrap_or(base);
            match event {
                Event::Start(Tag::Emphasis) => styles.push(style.add_modifier(Modifier::ITALIC)),
                Event::Start(Tag::Strong) => styles.push(style.add_modifier(Modifier::BOLD)),
                Event::Start(Tag::Strikethrough) => {
                    styles.push(style.add_modifier(Modifier::CROSSED_OUT));
                }
                Event::Start(
                    Tag::Link {
                        link_type,
                        dest_url,
                        id,
                        ..
                    }
                    | Tag::Image {
                        link_type,
                        dest_url,
                        id,
                        ..
                    },
                ) => {
                    // The parser resolves these against every definition in
                    // the source, the ones still to come included.
                    let destination = match link_type {
                        LinkType::Reference | LinkType::Collapsed | LinkType::Shortcut => {
                            self.destination(&id, range.start)
                        }
                        _ => Some(dest_url.into_string()),
                    };
                    let Some(to) = destination else {
                        self.unresolved.push((range.start, label(&id)));
                        let opening = match self.source[range.start..].starts_with('!') {
                            true => "![",
                            false => "[",
                        };
                        spans.push(Span::styled(opening, style));
                        // The parser leaves the empty brackets of `[text][]`
                        // out of the link's place in the source.
                        let end = match link_type {
                            LinkType::Collapsed if self.source[range.end..].starts_with("[]") => {
                                range.end + 2
                            }
                            _ => range.end,
                        };
                        links.push(OpenLink::AsWritten { end });
                        styles.push(style);
                        read = range.start + opening.len();
                        self.events.next();
                        continue;
                    };
                    links.push(OpenLink::Leads {
                        text: spans.len(),
                        to,
                    });
                    styles.push(style.patch(theme.style(Role::Link)));
                }
                Event::Start(Tag::Superscript | Tag::Subscript) => styles.push(style),
                Event::End(
                    TagEnd::Emphasis
                    | TagEnd::Strong
                    | TagEnd::Strikethrough
                    | TagEnd::Superscript
                    | TagEnd::Subscript,
                ) => {
                    styles.pop();
                }
                Event::End(TagEnd::Link | TagEnd::Image) => {
                    styles.pop();
                    match links.pop() {
                        Some(OpenLink::Leads { text, to }) => {
                            let shown: String = spans[text..].iter().map(|s| &*s.content).collect();
                            let target = to.strip_prefix("mailto:").unwrap_or(&to);
                            let target = layout::visible(target, 0);
                            if shown.is_empty() {
                                spans.push(Span::styled(target.into_owned(), style));
                            } else if shown != target {
                                spans.push(Span::styled(
                                    format!(" ({target})"),
                                    theme.style(Role::Dim),
                                ));
                            }
                        }
                        Some(OpenLink::AsWritten { end }) => {
                            let closing = self.source.get(read..end).unwrap_or_default();
                            spans.push(Span::styled(
                                layout::visible(closing, 0).into_owned(),
                                style,
                            ));
                        }
                        None => {}
                    }
                }
                Event::Start(_) | Event::End(_) | Event::Rule => break,
                Event::Text(text) | Event::InlineMath(text) | Event::DisplayMath(text) => {
                    spans.push(Span::styled(layout::visible(&text, 0).into_owned(), style));
                }
                Event::Code(code) => {
                    // Code is set apart by its colour alone, whatever it
                    // stands in: not bold in a heading, not slanted in
                    // emphasis.
                    let mut plain = style.patch(theme.style(Role::Code));
                    plain.add_modifier.remove(Modifier::BOLD | Modifier::ITALIC);
                    let code = Span::styled(layout::visible(&code, 0).into_owned(), plain);
                    if self.canvas.caps.color.has_color() {
                        spans.push(code);
                    } else {
                        // Without colour the backticks are what is left to
                        // show where a command begins and ends.
                        let tick = Span::styled("`", theme.style(Role::Dim));
                        spans.extend([tick.clone(), code, tick]);
                    }
                }
                Event::Html(html) | Event::InlineHtml(html) if is_line_break(&html) => {
                    spans.push(Span::raw("\n"));
                }
                Event::Html(html) | Event::InlineHtml(html) => {
                    spans.push(Span::styled(layout::visible(&html, 0).into_owned(), style));
                }
                Event::FootnoteReference(name) => {
                    let name = layout::visible(&name, 0);
                    spans.push(Span::styled(format!("[^{name}]"), style));
                }
                Event::SoftBreak => spans.push(Span::styled(" ", style)),
                Event::HardBreak => spans.push(Span::raw("\n")),
                Event::TaskListMarker(done) => {
                    let mark = if done { "[x] " } else { "[ ] " };
                    spans.push(Span::styled(mark, style));
                }
            }
            self.events.next();
            read = range.end;
        }
        spans
    }
}

/// A run of link definitions that no blank line and no block parts.
struct Defined {
    start: usize,
    /// Where the last of them ends.
    end: usize,
    /// The lines of those that are drawn. A definition is complete on the
    /// line it is written on, so they are settled.
    lines: Vec<Line<'static>>,
}

impl From<Defined> for Block {
    fn from(defined: Defined) -> Block {
        Block {
            start: defined.start,
            end: defined.end,
            settled: defined.lines.len(),
            lines: defined.lines,
            shape: Shape::Other,
        }
    }
}
