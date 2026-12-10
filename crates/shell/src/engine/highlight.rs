//! What each stretch of a command line is, from the engine's tokeniser, its
//! word parser and its knowledge of which commands exist.
//!
//! `brush-interactive` has a highlighter over the same parts. It is not
//! used: it looks for a command name only at the start of the line (in
//! `ls | grpe` nothing marks `grpe`), and after a double-quoted string it
//! colours every blank and comment as a string.

use brush_parser::word::{WordPiece, WordPieceWithSource};

use super::Engine;
use super::lex::{is_assignment, opens_command};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TokenKind {
    Plain,
    /// A command that exists: builtin, function, alias or program.
    Command,
    /// A command name nothing answers to.
    MissingCommand,
    Keyword,
    Quoted,
    /// `$name`, `${...}`, `$((...))`, `~`.
    Parameter,
    /// The `$(`, `)` and backticks of a command substitution; what is
    /// between them is a command line of its own.
    Substitution,
    Comment,
    /// A word starting with `-`.
    Option,
    /// A word that names a file or directory that exists.
    Path,
    Operator,
}

/// What may close a line that does not tokenise yet. Trying each lets a
/// string be coloured while it is typed, not only once its quote is closed.
const CLOSERS: [&str; 6] = ["", "\"", "'", ")", "`", "}"];

impl Engine {
    /// The line cut into stretches that cover all of it, in order. A
    /// command name that ends at `cursor` is still being typed and is not
    /// judged yet.
    pub(crate) fn highlight(&self, line: &str, cursor: usize) -> Vec<(TokenKind, String)> {
        let mut painter = Painter {
            engine: self,
            line,
            cursor,
            painted: 0,
            spans: Vec::new(),
        };
        // Painting follows substitutions into each other, one call deep
        // per level.
        let too_deep = super::lex::tokenize(line).is_some_and(|tokens| {
            super::lex::Outline::of(&tokens).deepest() > super::lex::MAX_NESTING
        });
        if !too_deep {
            painter.program(line, 0);
        }
        painter.gap(line.len());
        painter.spans
    }
}

struct Painter<'a> {
    engine: &'a Engine,
    line: &'a str,
    cursor: usize,
    /// Everything before this byte of the line has a span.
    painted: usize,
    spans: Vec<(TokenKind, String)>,
}

impl Painter<'_> {
    /// Gives the bytes up to `end` the kind `kind`.
    fn paint(&mut self, end: usize, kind: TokenKind) {
        let end = end.min(self.line.len());
        if end <= self.painted {
            return;
        }
        let Some(text) = self.line.get(self.painted..end) else {
            return;
        };
        match self.spans.last_mut() {
            Some((last, joined)) if *last == kind => joined.push_str(text),
            _ => self.spans.push((kind, text.to_owned())),
        }
        self.painted = end;
    }

    /// Covers what the tokeniser skipped up to `end`: blanks, and a comment
    /// from its `#` on.
    fn gap(&mut self, end: usize) {
        let end = end.min(self.line.len());
        let comment = self
            .line
            .get(self.painted..end)
            .and_then(|skipped| skipped.find('#'))
            .map(|at| self.painted + at);
        if let Some(comment) = comment {
            self.paint(comment, TokenKind::Plain);
            self.paint(end, TokenKind::Comment);
        } else {
            self.paint(end, TokenKind::Plain);
        }
    }

    /// Paints `text`, a command line that starts at byte `offset` of the
    /// whole line.
    fn program(&mut self, text: &str, offset: usize) {
        let options = self.engine.shell.parser_options();
        let tokens = CLOSERS.iter().find_map(|closer| {
            let closed = format!("{text}{closer}");
            brush_parser::tokenize_str_with_options(&closed, &options.tokenizer_options())
                .ok()
                .map(|tokens| (tokens, closed))
        });
        let Some((tokens, closed)) = tokens else {
            self.paint(offset + text.len(), TokenKind::Plain);
            return;
        };

        let mut at_command = true;
        let mut redirect_target = false;
        // `for` and `case` are followed by a word and then `in`.
        let mut expects_in = false;
        // After `;;` comes a `case` pattern or `esac`, not a command.
        let mut pattern = false;
        for token in tokens {
            match token {
                brush_parser::Token::Operator(operator, span) => {
                    self.gap(offset + span.start.byte_offset);
                    self.paint(offset + span.end.byte_offset, TokenKind::Operator);
                    match operator.as_str() {
                        ";;" | ";&" | ";;&" => {
                            at_command = false;
                            pattern = true;
                        }
                        "|" | "|&" | "||" | "&&" | ";" | "&" | "(" | ")" | "\n" => {
                            at_command = true;
                        }
                        _ => redirect_target = true,
                    }
                }
                brush_parser::Token::Word(word, span) => {
                    let start = offset + span.start.byte_offset;
                    let end = (offset + span.end.byte_offset).min(self.line.len());
                    self.gap(start);
                    let kind = if std::mem::take(&mut redirect_target) {
                        self.argument(&word)
                    } else if std::mem::take(&mut pattern) {
                        if word == "esac" {
                            TokenKind::Keyword
                        } else {
                            TokenKind::Plain
                        }
                    } else if at_command && is_assignment(&word) {
                        TokenKind::Plain
                    } else if at_command && opens_command(&word) {
                        TokenKind::Keyword
                    } else if at_command {
                        at_command = false;
                        expects_in = matches!(word.as_str(), "for" | "case" | "select");
                        self.command(&word, start, end)
                    } else if expects_in && word == "in" {
                        expects_in = false;
                        TokenKind::Keyword
                    } else if word.starts_with('-') {
                        TokenKind::Option
                    } else {
                        self.argument(&word)
                    };
                    let raw = closed
                        .get(span.start.byte_offset..span.end.byte_offset)
                        .unwrap_or_default();
                    self.word(raw, start, end, kind);
                }
            }
        }
    }

    /// What a word that is not a command name is: a path when it names
    /// something that exists, seen from the shell's working directory.
    /// Only a word that is what it says is looked up: one with quotes,
    /// expansions or patterns in it names nothing yet.
    fn argument(&self, word: &str) -> TokenKind {
        let literal = !word.is_empty()
            && !word
                .bytes()
                .any(|byte| b"$`'\"\\*?[]{}()<>|&;!#= \t\n".contains(&byte));
        if !literal {
            return TokenKind::Plain;
        }
        let shell = &self.engine.shell;
        let path = match word.strip_prefix('~') {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => match shell.env_str("HOME") {
                Some(home) => format!("{home}{rest}"),
                None => return TokenKind::Plain,
            },
            Some(_) => return TokenKind::Plain,
            None => word.to_owned(),
        };
        if shell.absolute_path(std::path::Path::new(&path)).exists() {
            TokenKind::Path
        } else {
            TokenKind::Plain
        }
    }

    /// What a word in command position is.
    fn command(&self, name: &str, start: usize, end: usize) -> TokenKind {
        let shell = &self.engine.shell;
        if shell.is_keyword(name) {
            return TokenKind::Keyword;
        }
        if shell.aliases().contains_key(name)
            || shell.funcs().get(name).is_some()
            || shell.builtins().get(name).is_some()
        {
            return TokenKind::Command;
        }
        if (start..=end).contains(&self.cursor) {
            return TokenKind::Plain;
        }
        let found = if brush_core::sys::fs::contains_path_separator(name) {
            shell.absolute_path(std::path::Path::new(name)).exists()
        } else {
            shell.find_first_executable_in_path(name).is_some()
        };
        if found {
            TokenKind::Command
        } else {
            TokenKind::MissingCommand
        }
    }

    /// Paints the word at `start..end`: its quoted parts, expansions and
    /// substitutions as what they are, the rest as `kind`. `raw` is the
    /// word's source text, closed if the line leaves it open.
    fn word(&mut self, raw: &str, start: usize, end: usize, kind: TokenKind) {
        let pieces = brush_parser::word::parse(raw, &self.engine.shell.parser_options());
        for piece in pieces.into_iter().flatten() {
            self.piece(piece, start, kind);
        }
        self.paint(end, kind);
    }

    fn piece(&mut self, piece: WordPieceWithSource, word_start: usize, kind: TokenKind) {
        let start = word_start + piece.start_index;
        let end = word_start + piece.end_index;
        self.paint(start, kind);
        match piece.piece {
            WordPiece::SingleQuotedText(_)
            | WordPiece::AnsiCQuotedText(_)
            | WordPiece::EscapeSequence(_) => self.paint(end, TokenKind::Quoted),
            WordPiece::DoubleQuotedSequence(pieces)
            | WordPiece::GettextDoubleQuotedSequence(pieces) => {
                for piece in pieces {
                    self.piece(piece, word_start, TokenKind::Quoted);
                }
                self.paint(end, TokenKind::Quoted);
            }
            WordPiece::ParameterExpansion(_)
            | WordPiece::TildeExpansion(_)
            | WordPiece::ArithmeticExpression(_) => self.paint(end, TokenKind::Parameter),
            WordPiece::CommandSubstitution(command) => {
                self.substitution(&command, start + "$(".len(), end);
            }
            WordPiece::BackquotedCommandSubstitution(command) => {
                self.substitution(&command, start + "`".len(), end);
            }
            WordPiece::Text(_) => self.paint(end, kind),
        }
    }

    /// Paints a command substitution whose command starts at `inside`.
    fn substitution(&mut self, command: &str, inside: usize, end: usize) {
        self.paint(inside, TokenKind::Substitution);
        // The command is painted from the line itself; if the parser's
        // text is not what stands there (an escape was resolved), the
        // offsets would not line up, and the stretch is left plain.
        if self.line.get(inside..inside + command.len()) == Some(command) {
            self.program(command, inside);
            self.gap(inside + command.len());
        } else {
            self.paint(end.saturating_sub(1), TokenKind::Plain);
        }
        self.paint(end, TokenKind::Substitution);
    }
}
