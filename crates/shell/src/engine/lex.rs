//! The engine's tokeniser, for what the front end must work out from a line
//! as text: where a command starts (completion), which words are command
//! names (alias expansion), and whether the constructs it opens are closed
//! (reading a program that spans lines).

use std::ops::Range;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lexeme {
    Word,
    Operator,
}

/// A token and the bytes of the line it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Token {
    pub kind: Lexeme,
    /// Source text: quotes and escapes are still in it.
    pub text: String,
    pub start: usize,
    pub end: usize,
}

impl Token {
    /// An operator after which a new command starts. Any other operator is
    /// a redirection, whose next word is its target.
    pub(crate) fn separates_commands(&self) -> bool {
        self.kind == Lexeme::Operator
            && matches!(
                self.text.as_str(),
                "|" | "|&" | "||" | "&&" | ";" | ";;" | ";&" | ";;&" | "&" | "(" | ")" | "\n"
            )
    }
}

/// `None` for text that does not tokenise yet (an open quote or
/// substitution).
pub(crate) fn tokenize(line: &str) -> Option<Vec<Token>> {
    let tokens = brush_parser::tokenize_str(line).ok()?;
    Some(
        tokens
            .into_iter()
            .map(|token| {
                let (kind, text, span) = match token {
                    brush_parser::Token::Operator(text, span) => (Lexeme::Operator, text, span),
                    brush_parser::Token::Word(text, span) => (Lexeme::Word, text, span),
                };
                Token {
                    kind,
                    text,
                    start: span.start.byte_offset,
                    end: span.end.byte_offset,
                }
            })
            .collect(),
    )
}

/// A reserved word after which a command name is still to come.
pub(crate) fn opens_command(word: &str) -> bool {
    matches!(
        word,
        "if" | "then" | "elif" | "else" | "do" | "while" | "until" | "!" | "{" | "time"
    )
}

/// `NAME=value`, `NAME+=value` or `NAME[index]=value`: an assignment before
/// the command name.
pub(crate) fn is_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    let name = name.strip_suffix('+').unwrap_or(name);
    let name = match name.split_once('[') {
        Some((base, index)) if index.ends_with(']') => base,
        Some(_) => return false,
        None => name,
    };
    brush_core::env::valid_variable_name(name)
}

/// How deeply a program may nest compound commands and substitutions. The
/// engine's parser and interpreter recurse once per level, on a stack that
/// [`crate::startup`] sizes for this limit; text beyond it is refused before
/// it is parsed.
pub(crate) const MAX_NESTING: usize = 1000;

/// The command texts inside a word: what stands between `$(` and `)` or
/// between backticks, at any depth of double quotes, as byte ranges of
/// `word`.
pub(crate) fn substitutions(word: &str) -> Vec<Range<usize>> {
    use brush_parser::word::{WordPiece, WordPieceWithSource};

    fn collect(pieces: Vec<WordPieceWithSource>, word: &str, found: &mut Vec<Range<usize>>) {
        for piece in pieces {
            let (command, opener) = match piece.piece {
                WordPiece::DoubleQuotedSequence(inner)
                | WordPiece::GettextDoubleQuotedSequence(inner) => {
                    collect(inner, word, found);
                    continue;
                }
                WordPiece::CommandSubstitution(command) => (command, "$("),
                WordPiece::BackquotedCommandSubstitution(command) => (command, "`"),
                _ => continue,
            };
            // The parser resolves escapes inside backticks; when its text
            // is not what stands in the word, the range would be wrong.
            let start = piece.start_index + opener.len();
            let range = start..start + command.len();
            if word.get(range.clone()) == Some(command.as_str()) {
                found.push(range);
            }
        }
    }

    let mut found = Vec::new();
    if (word.contains("$(") || word.contains('`'))
        && let Ok(pieces) = brush_parser::word::parse(word, &brush_parser::ParserOptions::default())
    {
        collect(pieces, word, &mut found);
    }
    found
}

/// What the grammar makes of a token, as far as the front end must know.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    /// A word where a command name stands.
    CommandName,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Open {
    /// `( list )`, or the `()` of a function definition.
    Paren,
    /// `<( list )` or `>( list )`: an argument, not a command.
    ProcessSubstitution,
    Brace,
    If,
    /// `while`, `until`, `for` or `select`, up to `done`.
    Loop,
    Case(CasePart),
    /// `(( ... ))` with this many parentheses still open.
    Arithmetic(usize),
    /// `name=( ... )`
    ArrayLiteral,
    /// `[[ ... ]]`
    Condition,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CasePart {
    /// Between `case` and `in`.
    Subject,
    /// Up to the `)` that ends a pattern list.
    Pattern,
    /// The commands of a clause, up to `;;`.
    Body,
}

/// The compound commands a token sequence opens and closes. Feed it tokens
/// in order; it says which words are command names and keeps count of what
/// is still open.
///
/// It reads reserved words where the grammar would, without parsing: enough
/// to tell `fi` the keyword from `fi` the argument, a `case` pattern from a
/// command, and an array literal or `(( ))` from a subshell.
#[derive(Debug, Clone)]
pub(crate) struct Outline {
    open: Vec<Open>,
    at_command: bool,
    redirect_target: bool,
    /// The next word is the name after `function`.
    function_name: bool,
    /// Where the previous token ended, and what it was.
    previous: Option<(usize, Before)>,
    deepest: usize,
    stray_closer: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Before {
    /// `(`, and nothing of note happened to it yet.
    OpeningParen,
    /// `<` or `>`.
    Redirection,
    /// A word ending in `=`: an assignment whose value is still to come.
    EmptyAssignment,
    Other,
}

/// What the token just before this one was, when nothing separates the two.
#[derive(Debug, Clone, Copy)]
struct Adjacent {
    paren: bool,
    redirection: bool,
    assignment: bool,
}

impl Default for Outline {
    fn default() -> Self {
        Outline {
            open: Vec::new(),
            at_command: true,
            redirect_target: false,
            function_name: false,
            previous: None,
            deepest: 0,
            stray_closer: false,
        }
    }
}

impl Outline {
    pub(crate) fn of(tokens: &[Token]) -> Outline {
        let mut outline = Outline::default();
        for token in tokens {
            outline.feed(token);
        }
        outline
    }

    /// Nothing that was opened is still open.
    pub(crate) fn is_closed(&self) -> bool {
        self.open.is_empty()
    }

    /// A closing word (`fi`, `done`, `}`, `)`, ...) stood where nothing was
    /// open for it to close. No further input makes that a program.
    pub(crate) fn has_stray_closer(&self) -> bool {
        self.stray_closer
    }

    /// The deepest nesting seen, substitutions inside words included.
    pub(crate) fn deepest(&self) -> usize {
        self.deepest
    }

    /// Makes the next word a command name: the value of an alias ended in
    /// a blank.
    pub(crate) fn expect_command(&mut self) {
        self.at_command = true;
    }

    pub(crate) fn feed(&mut self, token: &Token) -> Role {
        let adjacent = |before: Before| self.previous == Some((token.start, before));
        let after_paren = adjacent(Before::OpeningParen);
        let after_redirection = adjacent(Before::Redirection);
        let after_assignment = adjacent(Before::EmptyAssignment);
        let mut now = Before::Other;

        let role = match token.kind {
            // A here-document's body arrives as a word that ends in a line
            // break, and its end marker as an empty one.
            Lexeme::Word if token.text.ends_with('\n') || token.start == token.end => {
                return Role::Other;
            }
            Lexeme::Word => {
                let within = self.open.len() + nesting_within(&token.text);
                let role = self.word(&token.text, &mut now);
                self.deepest = self.deepest.max(within).max(self.open.len());
                role
            }
            Lexeme::Operator => {
                let before = Adjacent {
                    paren: after_paren,
                    redirection: after_redirection,
                    assignment: after_assignment,
                };
                self.operator(&token.text, before, &mut now);
                self.deepest = self.deepest.max(self.open.len());
                Role::Other
            }
        };
        self.previous = Some((token.end, now));
        role
    }

    fn word(&mut self, word: &str, now: &mut Before) -> Role {
        match self.open.last().copied() {
            Some(Open::Arithmetic(_) | Open::ArrayLiteral) => return Role::Other,
            Some(Open::Condition) => {
                if word == "]]" {
                    self.open.pop();
                }
                return Role::Other;
            }
            Some(Open::Case(CasePart::Subject)) => {
                if word == "in" {
                    self.replace_top(Open::Case(CasePart::Pattern));
                }
                return Role::Other;
            }
            Some(Open::Case(CasePart::Pattern)) => {
                if word == "esac" {
                    self.open.pop();
                    self.at_command = false;
                }
                return Role::Other;
            }
            _ => {}
        }
        if std::mem::take(&mut self.redirect_target) {
            return Role::Other;
        }
        if std::mem::take(&mut self.function_name) {
            self.at_command = true;
            return Role::Other;
        }
        if !self.at_command {
            return Role::Other;
        }
        if is_assignment(word) {
            if word.ends_with('=') {
                *now = Before::EmptyAssignment;
            }
            return Role::Other;
        }

        let top = self.open.last().copied();
        match word {
            "if" => self.open.push(Open::If),
            "while" | "until" => self.open.push(Open::Loop),
            "for" | "select" => {
                self.open.push(Open::Loop);
                self.at_command = false;
            }
            "case" => {
                self.open.push(Open::Case(CasePart::Subject));
                self.at_command = false;
            }
            "{" => self.open.push(Open::Brace),
            "[[" => {
                self.open.push(Open::Condition);
                self.at_command = false;
            }
            "function" => self.function_name = true,
            "!" | "time" => {}
            "then" | "elif" | "else" => self.stray_closer |= top != Some(Open::If),
            "do" => self.stray_closer |= top != Some(Open::Loop),
            "fi" => self.close(Open::If),
            "done" => self.close(Open::Loop),
            "}" => self.close(Open::Brace),
            "esac" => self.close(Open::Case(CasePart::Body)),
            _ => {
                self.at_command = false;
                return Role::CommandName;
            }
        }
        Role::Other
    }

    /// Ends the construct `expected` at a closing word.
    fn close(&mut self, expected: Open) {
        if self.open.last() == Some(&expected) {
            self.open.pop();
        } else {
            self.stray_closer = true;
        }
        self.at_command = false;
    }

    fn replace_top(&mut self, open: Open) {
        if let Some(top) = self.open.last_mut() {
            *top = open;
        }
    }

    fn operator(&mut self, operator: &str, before: Adjacent, now: &mut Before) {
        match (self.open.last().copied(), operator) {
            (Some(Open::Arithmetic(parens)), "(") => self.replace_top(Open::Arithmetic(parens + 1)),
            (Some(Open::Arithmetic(1)), ")") => {
                self.open.pop();
                self.at_command = false;
            }
            (Some(Open::Arithmetic(parens)), ")") => self.replace_top(Open::Arithmetic(parens - 1)),
            (Some(Open::Arithmetic(_)), _) => {}
            (Some(Open::ArrayLiteral), ")") => {
                self.open.pop();
                self.at_command = true;
            }
            (Some(Open::ArrayLiteral | Open::Condition | Open::Case(CasePart::Subject)), _) => {}
            (Some(Open::Case(CasePart::Pattern)), ")") => {
                self.replace_top(Open::Case(CasePart::Body));
                self.at_command = true;
            }
            (Some(Open::Case(CasePart::Pattern)), _) => {}
            (Some(Open::Case(CasePart::Body)), ";;" | ";&" | ";;&") => {
                self.replace_top(Open::Case(CasePart::Pattern));
                self.redirect_target = false;
            }
            // `((`: the subshell the first parenthesis seemed to open is an
            // arithmetic command.
            (Some(Open::Paren), "(") if before.paren => self.replace_top(Open::Arithmetic(2)),
            (_, "(") => {
                self.open.push(if before.redirection {
                    Open::ProcessSubstitution
                } else if before.assignment {
                    Open::ArrayLiteral
                } else {
                    *now = Before::OpeningParen;
                    Open::Paren
                });
                self.redirect_target = false;
                self.at_command = true;
            }
            (Some(Open::Paren), ")") => {
                self.open.pop();
                self.at_command = true;
            }
            (Some(Open::ProcessSubstitution), ")") => {
                self.open.pop();
                self.at_command = false;
            }
            (_, ")") => self.stray_closer = true,
            (_, "|" | "|&" | "||" | "&&" | ";" | ";;" | ";&" | ";;&" | "&" | "\n") => {
                self.at_command = true;
                self.redirect_target = false;
            }
            (_, redirection) => {
                self.redirect_target = true;
                if matches!(redirection, "<" | ">") {
                    *now = Before::Redirection;
                }
            }
        }
    }
}

/// How deeply substitutions and groupings nest inside one word, counted
/// from its brackets: an upper bound, which is what a limit needs.
fn nesting_within(word: &str) -> usize {
    let mut depth = 0_usize;
    let mut deepest = 0;
    for byte in word.bytes() {
        match byte {
            b'(' | b'{' => {
                depth += 1;
                deepest = deepest.max(depth);
            }
            b')' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    deepest.max(word.bytes().filter(|byte| *byte == b'`').count() / 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_carry_their_source_bytes() {
        let line = "echo 'a b' | tr a-z A-Z";
        let tokens = tokenize(line).expect("tokenises");
        let spelled: Vec<&str> = tokens.iter().map(|t| &line[t.start..t.end]).collect();
        assert_eq!(spelled, ["echo", "'a b'", "|", "tr", "a-z", "A-Z"]);
        assert!(tokens[2].separates_commands());
        assert!(!tokens[1].separates_commands());
    }

    #[test]
    fn an_open_quote_does_not_tokenise() {
        assert!(tokenize("echo 'unfinished").is_none());
    }

    #[test]
    fn assignments_are_told_from_words_with_an_equals_sign() {
        for word in ["A=1", "PATH+=:/x", "arr[2]=x", "_x=", "a1="] {
            assert!(is_assignment(word), "{word}");
        }
        for word in ["=x", "1a=2", "--color=auto", "a-b=c", "plain", "a[=b"] {
            assert!(!is_assignment(word), "{word}");
        }
    }

    fn command_names(line: &str) -> Vec<String> {
        let tokens = tokenize(line).expect("tokenises");
        let mut outline = Outline::default();
        tokens
            .iter()
            .filter(|token| outline.feed(token) == Role::CommandName)
            .map(|token| token.text.clone())
            .collect()
    }

    #[test]
    fn command_names_are_found_where_the_grammar_puts_them() {
        for (line, expected) in [
            ("a b; c | d && e", &["a", "c", "d", "e"][..]),
            (
                "if a; then b; elif c; then d; else e; fi",
                &["a", "b", "c", "d", "e"],
            ),
            ("for x in a b; do c; done", &["c"]),
            (
                "while a; do b; done; until c; do d; done",
                &["a", "b", "c", "d"],
            ),
            (
                "case a in b) c;; (d|e) f;& g) h;; esac; i",
                &["c", "f", "h", "i"],
            ),
            ("case a in b) c; esac", &["c"]),
            ("arr=(a b); c", &["c"]),
            ("arr+=(a) c", &["c"]),
            ("(( a = 5 )) && b", &["b"]),
            ("for ((i=0;i<3;i++)); do a; done", &["a"]),
            ("( a; (b) ) > out; c", &["a", "b", "c"]),
            ("a <(b c) >(d) e", &["a", "b", "d"]),
            (
                "f() { a; }; function g { b; }; function h() { c; }",
                &["f", "a", "b", "c"],
            ),
            ("[[ a && ( b || c ) ]] && d", &["d"]),
            ("A=1 B=2 a; ! b; time c", &["a", "b", "c"]),
            ("> out a b < in", &["a"]),
            ("cat <<EOF\nbody\nEOF\na", &["cat", "a"]),
        ] {
            assert_eq!(command_names(line), expected, "{line}");
        }
    }

    fn outline(line: &str) -> Outline {
        Outline::of(&tokenize(line).expect("tokenises"))
    }

    #[test]
    fn open_constructs_are_counted_and_stray_closers_noticed() {
        for line in [
            "if a; then",
            "for x in a; do b",
            "{ a;",
            "( a",
            "case a in",
            "case a in b) c",
        ] {
            let outline = outline(line);
            assert!(
                !outline.is_closed() && !outline.has_stray_closer(),
                "{line}"
            );
        }
        for line in [
            "if a; then b; fi",
            "{ a; }",
            "(a)",
            "case a in b) c;; esac",
            "echo fi done }",
        ] {
            let outline = outline(line);
            assert!(outline.is_closed() && !outline.has_stray_closer(), "{line}");
        }
        for line in [
            "fi",
            "echo hi; fi",
            "echo hi; }",
            "true; done",
            "if true; then echo x; done",
            "a )",
            "true; esac",
            "do a; done",
        ] {
            assert!(outline(line).has_stray_closer(), "{line}");
        }
    }

    #[test]
    fn nesting_is_measured_across_tokens_and_inside_words() {
        assert_eq!(outline("a").deepest(), 0);
        assert_eq!(outline("( ( ( a ) ) )").deepest(), 3);
        assert_eq!(outline("if a; then { b; }; fi").deepest(), 2);
        assert_eq!(outline("echo $(a $(b $(c)))").deepest(), 3);
        assert_eq!(outline("( echo `a` )").deepest(), 2);
    }

    #[test]
    fn substitutions_are_located_inside_a_word() {
        let texts = |word: &str| -> Vec<String> {
            substitutions(word)
                .into_iter()
                .map(|range| word[range].to_owned())
                .collect()
        };
        assert_eq!(texts("$(ll a)"), ["ll a"]);
        assert_eq!(texts("\"x $(ll inner) y\""), ["ll inner"]);
        assert_eq!(texts("`ll bt`"), ["ll bt"]);
        assert_eq!(texts("a$(b)c$(d)"), ["b", "d"]);
        assert!(texts("'$(ll)'").is_empty());
        assert!(texts("plain").is_empty());
    }
}
