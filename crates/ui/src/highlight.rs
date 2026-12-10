//! Syntax highlighting for code shown to the user.
//!
//! Grammars come from `syntect`; colours do not. A token's scope is mapped
//! to one of the terminal's own palette colours, so highlighted code follows
//! the user's theme like the rest of the interface. Two palette colours are
//! left out. Red means danger in this interface and nothing else, except in
//! a diff, where a removed line is red everywhere. Blue is close to
//! unreadable on the dark backgrounds of several common terminals.

use std::sync::LazyLock;

use gpterminal_core::settings::ThemeMode;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use syntect::parsing::{ParseState, Scope, ScopeStack, SyntaxReference, SyntaxSet};

use crate::layout::{self, Breaks};
use crate::style::{Caps, Role, Theme};

#[cfg(test)]
mod tests;

#[cfg(test)]
thread_local! {
    static GRAMMAR_RUNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many lines this thread has given to a grammar: what a test counts
/// to show that a line is highlighted once and not again.
#[cfg(test)]
pub(crate) fn grammar_runs() -> usize {
    GRAMMAR_RUNS.get()
}

/// Loading the grammars costs tens of milliseconds, so it waits for the
/// first code block that names a language on a stream that shows colour.
static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(SyntaxSet::load_defaults_newlines);

/// Labels that models put on fences, and that the code tool is called
/// with, for which the bundled grammars have another name or only a close
/// relative: TypeScript is read as JavaScript, which gets its keywords,
/// strings and comments right.
const ALIASES: &[(&str, &str)] = &[
    ("typescript", "js"),
    ("ts", "js"),
    ("tsx", "js"),
    ("jsx", "js"),
    ("node", "js"),
    ("shell", "sh"),
    ("golang", "go"),
    ("csharp", "cs"),
    ("c#", "cs"),
    ("objc", "m"),
    ("python3", "py"),
    ("jsonc", "json"),
    ("json5", "json"),
];

/// A grammar is not run over a line longer than this, in bytes. Several of
/// the bundled grammars take time that grows with the square of a line's
/// length, and a line this long is data more often than code.
const LONGEST_HIGHLIGHTED_LINE: usize = 400;

/// Nor over a line with a longer unbroken run of blanks or of anything
/// else, in bytes. Such a run is where that square comes from: an encoded
/// blob costs the JavaScript, Rust and C# grammars tens of milliseconds
/// per kilobyte, and a run of spaces does the same to the CSS, shell and
/// SQL ones. Up to this length the worst of them stays within a few
/// milliseconds.
const LONGEST_HIGHLIGHTED_RUN: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Paint {
    Plain,
    Comment,
    Color(Color),
    Modifier(Modifier),
}

/// The most specific entry that is a prefix of a token's innermost scope
/// decides; a scope with no entry defers to the scope around it. `source`
/// stops that walk, so code embedded in a string is not painted as string.
const PALETTE: &[(&str, Paint)] = &[
    ("source", Paint::Plain),
    ("comment", Paint::Comment),
    ("meta.diff", Paint::Comment),
    ("string", Paint::Color(Color::Green)),
    ("constant", Paint::Color(Color::Yellow)),
    ("constant.character.escape", Paint::Color(Color::Cyan)),
    ("keyword", Paint::Color(Color::Magenta)),
    ("keyword.operator", Paint::Plain),
    ("keyword.operator.word", Paint::Color(Color::Magenta)),
    ("storage", Paint::Color(Color::Magenta)),
    ("entity.name", Paint::Color(Color::Cyan)),
    ("entity.other.attribute-name", Paint::Color(Color::Yellow)),
    ("entity.other.inherited-class", Paint::Color(Color::Cyan)),
    ("support.function", Paint::Color(Color::Cyan)),
    ("support.type", Paint::Color(Color::Cyan)),
    ("support.class", Paint::Color(Color::Cyan)),
    ("variable.function", Paint::Color(Color::Cyan)),
    ("markup.heading", Paint::Modifier(Modifier::BOLD)),
    ("markup.bold", Paint::Modifier(Modifier::BOLD)),
    ("markup.italic", Paint::Modifier(Modifier::ITALIC)),
    ("markup.inserted", Paint::Color(Color::Green)),
    ("markup.deleted", Paint::Color(Color::Red)),
];

static SCOPES: LazyLock<Vec<(Scope, Paint)>> = LazyLock::new(|| {
    PALETTE
        .iter()
        .filter_map(|&(name, paint)| Some((Scope::new(name).ok()?, paint)))
        .collect()
});

/// Highlights source one line at a time, carrying the grammar's state from
/// each line to the next, so text can be highlighted as it streams in.
///
/// An unknown language, a stream without colour and a grammar that fails
/// all give plain text. So does a line the grammar would take too long
/// over: it is passed by, and the grammar carries on from the line before
/// it.
#[derive(Debug, Clone)]
pub struct Highlighter {
    grammar: Option<Grammar>,
    comment: Style,
}

#[derive(Debug, Clone)]
struct Grammar {
    parse: ParseState,
    scopes: ScopeStack,
}

impl Highlighter {
    /// `language` is a fence label: a language name or a file extension.
    pub fn new(language: &str, theme: Theme) -> Highlighter {
        let grammar = theme
            .color()
            .has_color()
            .then(|| syntax_for(language))
            .flatten()
            .map(|syntax| Grammar {
                parse: ParseState::new(syntax),
                scopes: ScopeStack::new(),
            });
        Highlighter {
            grammar,
            comment: theme.style(Role::Dim),
        }
    }

    /// The styled text of the next line of the source, given without its
    /// line ending. Tabs are expanded and control characters made visible,
    /// so the result is safe to print.
    pub fn line(&mut self, line: &str) -> Vec<Span<'static>> {
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut column = 0;
        for (text, style) in self.tokens(line) {
            let text = layout::visible(text, column);
            if text.is_empty() {
                continue;
            }
            column += layout::width(&text);
            match spans.last_mut() {
                Some(span) if span.style == style => span.content.to_mut().push_str(&text),
                _ => spans.push(Span::styled(text.into_owned(), style)),
            }
        }
        spans
    }

    fn tokens<'a>(&mut self, line: &'a str) -> Vec<(&'a str, Style)> {
        let plain = vec![(line, Style::new())];
        if costly(line) {
            return plain;
        }
        let Some(grammar) = &mut self.grammar else {
            return plain;
        };
        #[cfg(test)]
        GRAMMAR_RUNS.set(GRAMMAR_RUNS.get() + 1);
        // The grammars are compiled for lines that end in a line feed.
        let Ok(ops) = grammar.parse.parse_line(&format!("{line}\n"), &SYNTAXES) else {
            self.grammar = None;
            return plain;
        };
        let mut tokens = Vec::new();
        let mut from = 0;
        for (at, op) in &ops {
            let at = (*at).min(line.len());
            if at > from {
                tokens.push((&line[from..at], style_of(&grammar.scopes, self.comment)));
                from = at;
            }
            if grammar.scopes.apply(op).is_err() {
                self.grammar = None;
                return plain;
            }
        }
        if from < line.len() {
            tokens.push((&line[from..], style_of(&grammar.scopes, self.comment)));
        }
        tokens
    }
}

/// Whether a grammar could take long enough over `line` to be noticed.
fn costly(line: &str) -> bool {
    line.len() > LONGEST_HIGHLIGHTED_LINE
        || line
            .as_bytes()
            .chunk_by(|a, b| a.is_ascii_whitespace() == b.is_ascii_whitespace())
            .any(|run| run.len() > LONGEST_HIGHLIGHTED_RUN)
}

fn style_of(scopes: &ScopeStack, comment: Style) -> Style {
    let paint = scopes
        .as_slice()
        .iter()
        .rev()
        .find_map(|&scope| {
            SCOPES
                .iter()
                .filter(|(prefix, _)| prefix.is_prefix_of(scope))
                .max_by_key(|(prefix, _)| prefix.len())
                .map(|&(_, paint)| paint)
        })
        .unwrap_or(Paint::Plain);
    match paint {
        Paint::Plain => Style::new(),
        Paint::Comment => comment,
        Paint::Color(color) => Style::new().fg(color),
        Paint::Modifier(modifier) => Style::new().add_modifier(modifier),
    }
}

/// `code` highlighted as `language` and broken into rows no wider than the
/// stream.
pub fn highlight(code: &str, language: &str, caps: &Caps, mode: ThemeMode) -> Vec<Line<'static>> {
    let mut highlighter = Highlighter::new(language, caps.theme(mode));
    code.lines()
        .flat_map(|line| {
            layout::wrap(
                &highlighter.line(line),
                usize::from(caps.width),
                Breaks::Anywhere,
            )
        })
        .collect()
}

fn syntax_for(language: &str) -> Option<&'static SyntaxReference> {
    let label = language.trim().to_lowercase();
    if label.is_empty() {
        return None;
    }
    let token = ALIASES
        .iter()
        .find(|(alias, _)| *alias == label)
        .map_or(label.as_str(), |(_, token)| token);
    SYNTAXES
        .find_syntax_by_token(token)
        .filter(|syntax| syntax.scope != SYNTAXES.find_syntax_plain_text().scope)
}
