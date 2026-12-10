//! Shell words as the policy reads them.
//!
//! The parser's AST stops at words: a word is raw source text. This module
//! takes one apart with the word parser and says what it will be at run
//! time: a fixed string, or something the shell computes.

use brush_parser::ParserOptions;
use brush_parser::word::{
    self, BraceExpressionMember, BraceExpressionOrText, Parameter, ParameterExpr, TildeExpr,
    WordPiece, WordPieceWithSource,
};

use super::{PARSER_FAILED, WORD_TOO_DEEP, guarded};

/// How many words one brace expression may stand for before the policy stops
/// enumerating them and treats the word as computed at run time.
const MAX_BRACE_WORDS: usize = 64;

/// How deep expansions may nest inside one word (`${a:-${b:-...}}`).
const MAX_WORD_DEPTH: usize = 32;

/// One word of a command after quote removal.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Arg {
    /// For messages and path rules: quotes removed, a parameter as `$NAME`,
    /// anything else computed at run time as its source text. A tilde stays
    /// a tilde.
    pub shown: String,
    /// Nothing in the word is computed at run time: `shown` is its value,
    /// apart from tilde and pathname expansion.
    pub fixed: bool,
    /// Unquoted `*`, `?` or `[`.
    pub glob: bool,
    /// An unquoted parenthesis: an extended glob, or in zsh a glob qualifier,
    /// which can run code.
    pub group: bool,
    /// A command or process substitution somewhere inside.
    pub substitution: bool,
    /// The network fetcher a substitution inside runs, as written.
    pub fetched_by: Option<String>,
    /// What the word is when its parameters take the values the word itself
    /// supplies: `${F:-.env}` reads `.env` when `F` is not set. Present only
    /// when that differs from `shown`.
    pub otherwise: Option<String>,
}

impl Arg {
    /// A word the policy made up: the value is known.
    pub fn fixed(text: impl Into<String>) -> Self {
        Arg {
            shown: text.into(),
            fixed: true,
            ..Arg::default()
        }
    }

    /// A word whose value only the shell will know.
    pub fn computed(shown: impl Into<String>) -> Self {
        Arg {
            shown: shown.into(),
            ..Arg::default()
        }
    }

    pub fn literal(&self) -> Option<&str> {
        self.fixed.then_some(self.shown.as_str())
    }

    pub fn is(&self, text: &str) -> bool {
        self.literal() == Some(text)
    }

    /// Every text the word may stand for that the policy can read.
    pub fn readings(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.shown.as_str()).chain(self.otherwise.as_deref())
    }
}

/// What one word contains.
#[derive(Debug, Default)]
pub(super) struct Scan {
    pub arg: Arg,
    /// Variables the word reads, in source order, at any depth.
    pub parameters: Vec<String>,
    /// The source of every command substitution, at any depth.
    pub code: Vec<String>,
    /// Expanding the word assigns a variable: `${x:=y}`, `$((x = 1))`.
    pub assigns: bool,
    /// Expanding the word evaluates what a variable holds: as arithmetic
    /// (`$((x))`, `${a[$i]}`, `${s:$n}`), as a name (`${!x}`) or as a prompt
    /// (`${x@P}`). A value such as `a[$(cmd)]` then runs `cmd`, and values
    /// come from places the line does not show, such as file names.
    pub evaluates: bool,
    /// The word starts with a tilde the shell expands, as opposed to a
    /// quoted or escaped one, which names a file called `~`.
    pub tilde: bool,
    /// An expansion bash does not have, which the parser leaves as text, but
    /// zsh or ksh run: `${~x}` and `$~x` make the value a glob pattern, whose
    /// `e` qualifier runs code; `${(e)x}` expands the value again, command
    /// substitutions included; ksh's `${ cmd; }` runs `cmd`. Bash itself
    /// rejects these as a bad substitution.
    pub foreign: bool,
    /// Set when the word could not be read.
    pub error: Option<String>,
    /// The word could not be read because its expansions nest further than
    /// they are followed.
    pub too_deep: bool,
}

pub(super) fn scan(raw: &str, options: &ParserOptions) -> Scan {
    let mut scanner = Scanner::new(options);
    match guarded(|| word::parse(raw, options)) {
        Some(Ok(pieces)) => scanner.pieces(&pieces, false, Sink::Word),
        Some(Err(err)) => scanner.fail(raw, &err),
        None => scanner.fail(raw, &PARSER_FAILED),
    }
    scanner.finish()
}

/// The body of a here-document whose delimiter was not quoted: text in which
/// `$name`, `$(command)` and `` `command` `` expand.
pub(super) fn scan_heredoc(body: &str, options: &ParserOptions) -> Scan {
    let mut scanner = Scanner::new(options);
    match guarded(|| word::parse_heredoc(body, options)) {
        Some(Ok(pieces)) => scanner.pieces(&pieces, true, Sink::Word),
        Some(Err(err)) => scanner.fail(body, &err),
        None => scanner.fail(body, &PARSER_FAILED),
    }
    scanner.finish()
}

/// The words a word stands for once its brace expressions are expanded, as
/// source text. `None` when there are more than the policy will enumerate,
/// or when they could not be read.
pub(super) fn brace_expand(raw: &str, options: &ParserOptions) -> Option<Vec<String>> {
    if !raw.contains('{') {
        return Some(vec![raw.to_owned()]);
    }
    match guarded(|| word::parse_brace_expansions(raw, options))? {
        Ok(Some(parts)) => combine(&parts),
        // Not a brace expression after all; the shell leaves it as written.
        Ok(None) | Err(_) => Some(vec![raw.to_owned()]),
    }
}

fn combine(parts: &[BraceExpressionOrText]) -> Option<Vec<String>> {
    let mut words = vec![String::new()];
    for part in parts {
        let choices = match part {
            BraceExpressionOrText::Text(text) => vec![text.clone()],
            BraceExpressionOrText::Expr(members) => {
                let mut choices = Vec::new();
                for member in members {
                    choices.extend(member_words(member)?);
                    if choices.len() > MAX_BRACE_WORDS {
                        return None;
                    }
                }
                choices
            }
        };
        if words.len() * choices.len() > MAX_BRACE_WORDS {
            return None;
        }
        words = words
            .iter()
            .flat_map(|head| choices.iter().map(move |tail| format!("{head}{tail}")))
            .collect();
    }
    Some(words)
}

fn member_words(member: &BraceExpressionMember) -> Option<Vec<String>> {
    match member {
        BraceExpressionMember::Child(parts) => combine(parts),
        BraceExpressionMember::NumberSequence {
            start,
            end,
            increment,
            zero_padded_width,
        } => {
            let width = zero_padded_width.unwrap_or(0);
            sequence(*start, *end, *increment)
                .map(|numbers| numbers.map(|n| format!("{n:0width$}")).collect())
        }
        BraceExpressionMember::CharSequence {
            start,
            end,
            increment,
        } => sequence(
            i64::from(u32::from(*start)),
            i64::from(u32::from(*end)),
            *increment,
        )
        .map(|codes| {
            codes
                .filter_map(|code| u32::try_from(code).ok().and_then(char::from_u32))
                .map(String::from)
                .collect()
        }),
    }
}

/// The values of `{start..end..increment}`, or `None` when there are too many.
fn sequence(start: i64, end: i64, increment: i64) -> Option<impl Iterator<Item = i64>> {
    let step = increment.unsigned_abs().max(1);
    let count = start.abs_diff(end) / step + 1;
    if count > MAX_BRACE_WORDS as u64 {
        return None;
    }
    let ascending = end >= start;
    Some((0..count).map(move |index| {
        // Within range: `index * step` is at most the distance between the
        // two bounds.
        let offset = (index * step) as i64;
        if ascending {
            start + offset
        } else {
            start - offset
        }
    }))
}

/// Where the text of the pieces being read goes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sink {
    /// The word itself.
    Word,
    /// A value the word supplies for a parameter (`${x:-here}`): part of
    /// what the word may be, not of what it shows.
    Supplied,
    /// Nowhere: the pieces are searched for what they run and read.
    Nowhere,
}

struct Scanner<'a> {
    options: &'a ParserOptions,
    out: Scan,
    /// The word with every supplied value in place of its parameter.
    otherwise: String,
    depth: usize,
}

impl<'a> Scanner<'a> {
    fn new(options: &'a ParserOptions) -> Self {
        Scanner {
            options,
            out: Scan {
                arg: Arg {
                    fixed: true,
                    ..Arg::default()
                },
                ..Scan::default()
            },
            otherwise: String::new(),
            depth: 0,
        }
    }

    fn finish(mut self) -> Scan {
        if self.otherwise != self.out.arg.shown {
            self.out.arg.otherwise = Some(self.otherwise);
        }
        self.out
    }

    fn fail(&mut self, raw: &str, err: &dyn std::fmt::Display) {
        self.out.arg.fixed = false;
        if self.depth == 0 {
            self.out.arg.shown = raw.to_owned();
            self.otherwise = raw.to_owned();
        }
        self.out.error.get_or_insert_with(|| err.to_string());
    }

    fn pieces(&mut self, pieces: &[WordPieceWithSource], quoted: bool, into: Sink) {
        let top = into == Sink::Word;
        // The parser leaves a `$` it cannot read as an expansion as a text
        // piece of its own; what follows it says whether another shell would.
        let mut dollar = false;
        for piece in pieces {
            let after_dollar = std::mem::take(&mut dollar);
            match &piece.piece {
                WordPiece::Text(text) => {
                    if top && !quoted {
                        self.out.arg.glob |= text.contains(['*', '?', '[']);
                        self.out.arg.group |= text.contains('(');
                    }
                    self.out.foreign |= after_dollar && text.starts_with(['{', '~']);
                    dollar = text.ends_with('$');
                    // The old spelling of `$((...))`, which the word parser
                    // leaves as text.
                    self.out.evaluates |= text.contains("$[");
                    self.text(text, into);
                }
                WordPiece::SingleQuotedText(text) => self.text(text, into),
                WordPiece::AnsiCQuotedText(text) => self.text(&ansi_c(text), into),
                WordPiece::DoubleQuotedSequence(inner)
                | WordPiece::GettextDoubleQuotedSequence(inner) => self.pieces(inner, true, into),
                WordPiece::TildeExpansion(tilde) => {
                    self.out.tilde |= top && self.out.arg.shown.is_empty();
                    self.text(&tilde_text(tilde), into);
                }
                WordPiece::ParameterExpansion(expr) => {
                    let (name, supplied) = self.parameter(expr, into);
                    let shown = format!("${name}");
                    if top {
                        self.out.arg.shown.push_str(&shown);
                        self.out.arg.fixed = false;
                    }
                    if into != Sink::Nowhere && !supplied {
                        self.otherwise.push_str(&shown);
                    }
                }
                WordPiece::CommandSubstitution(code)
                | WordPiece::BackquotedCommandSubstitution(code) => {
                    self.out.code.push(code.clone());
                    self.out.arg.substitution = true;
                    self.computed(&format!("$({code})"), into);
                }
                WordPiece::EscapeSequence(sequence) => {
                    // `\x` stands for `x`; a backslash and the newline after
                    // it stand for nothing.
                    let escaped = sequence.strip_prefix('\\').unwrap_or(sequence);
                    if escaped != "\n" {
                        self.text(escaped, into);
                    }
                }
                WordPiece::ArithmeticExpression(expr) => {
                    self.arithmetic(&expr.value);
                    self.computed(&format!("$(({}))", expr.value), into);
                }
            }
        }
    }

    fn text(&mut self, text: &str, into: Sink) {
        if into == Sink::Word {
            self.out.arg.shown.push_str(text);
        }
        if into != Sink::Nowhere {
            self.otherwise.push_str(text);
        }
    }

    fn computed(&mut self, shown: &str, into: Sink) {
        if into == Sink::Word {
            self.out.arg.fixed = false;
        }
        self.text(shown, into);
    }

    /// Returns the name to show for the expansion and whether the word
    /// supplies a value for it, and searches the words nested in it:
    /// `${x:-$(cmd)}`, `${x/pattern/$(cmd)}`, `${a[$(cmd)]}`.
    fn parameter(&mut self, expr: &ParameterExpr, into: Sink) -> (String, bool) {
        use ParameterExpr as P;
        self.out.evaluates |= evaluates_its_value(expr);
        let mut words: Vec<&str> = Vec::new();
        // The value the expansion takes when the parameter decides so.
        let mut supplied: Option<&str> = None;
        let mut arithmetic: Vec<&str> = Vec::new();
        let parameter = match expr {
            P::Parameter { parameter, .. }
            | P::ParameterLength { parameter, .. }
            | P::Transform { parameter, .. } => parameter,
            P::UseDefaultValues {
                parameter,
                default_value,
                ..
            } => {
                supplied = default_value.as_deref();
                parameter
            }
            P::AssignDefaultValues {
                parameter,
                default_value,
                ..
            } => {
                self.out.assigns = true;
                supplied = default_value.as_deref();
                parameter
            }
            P::IndicateErrorIfNullOrUnset {
                parameter,
                error_message,
                ..
            } => {
                words.extend(error_message.as_deref());
                parameter
            }
            P::UseAlternativeValue {
                parameter,
                alternative_value,
                ..
            } => {
                supplied = alternative_value.as_deref();
                parameter
            }
            P::RemoveSmallestSuffixPattern {
                parameter, pattern, ..
            }
            | P::RemoveLargestSuffixPattern {
                parameter, pattern, ..
            }
            | P::RemoveSmallestPrefixPattern {
                parameter, pattern, ..
            }
            | P::RemoveLargestPrefixPattern {
                parameter, pattern, ..
            }
            | P::UppercaseFirstChar {
                parameter, pattern, ..
            }
            | P::UppercasePattern {
                parameter, pattern, ..
            }
            | P::LowercaseFirstChar {
                parameter, pattern, ..
            }
            | P::LowercasePattern {
                parameter, pattern, ..
            } => {
                words.extend(pattern.as_deref());
                parameter
            }
            P::Substring {
                parameter,
                offset,
                length,
                ..
            } => {
                arithmetic.push(&offset.value);
                arithmetic.extend(length.as_ref().map(|length| length.value.as_str()));
                parameter
            }
            P::ReplaceSubstring {
                parameter,
                pattern,
                replacement,
                ..
            } => {
                words.push(pattern);
                words.extend(replacement.as_deref());
                parameter
            }
            P::VariableNames { prefix, .. } => return (format!("{{!{prefix}*}}"), false),
            P::MemberKeys { variable_name, .. } => {
                self.out.parameters.push(variable_name.clone());
                return (format!("{{!{variable_name}[@]}}"), false);
            }
        };

        let shown = match parameter {
            Parameter::Named(name) | Parameter::NamedWithAllIndices { name, .. } => {
                self.out.parameters.push(name.clone());
                name.clone()
            }
            Parameter::NamedWithIndex { name, index } => {
                self.out.parameters.push(name.clone());
                // A subscript is evaluated: `${a[$(cmd)]}` runs `cmd`.
                arithmetic.push(index);
                name.clone()
            }
            Parameter::Positional(position) => position.to_string(),
            Parameter::Special(special) => special.to_string(),
        };
        if let Some(text) = supplied {
            let into = if into == Sink::Nowhere {
                Sink::Nowhere
            } else {
                Sink::Supplied
            };
            self.nested_word(text, into);
        }
        for text in words {
            self.nested_word(text, Sink::Nowhere);
        }
        for text in arithmetic {
            self.arithmetic(text);
        }
        (shown, supplied.is_some() && into != Sink::Nowhere)
    }

    fn nested_word(&mut self, raw: &str, into: Sink) {
        if self.depth >= MAX_WORD_DEPTH {
            self.out.too_deep = true;
            self.fail(raw, &WORD_TOO_DEEP);
            return;
        }
        self.depth += 1;
        let options = self.options;
        match guarded(|| word::parse(raw, options)) {
            Some(Ok(pieces)) => self.pieces(&pieces, false, into),
            Some(Err(err)) => self.fail(raw, &err),
            None => self.fail(raw, &PARSER_FAILED),
        }
        self.depth -= 1;
    }

    /// Arithmetic is not parsed as such. What matters to the policy is which
    /// variables it reads, whether it assigns one, and what it substitutes.
    fn arithmetic(&mut self, text: &str) {
        let mut rest = text;
        while let Some(start) = rest.find(|c: char| c.is_ascii_alphabetic() || c == '_') {
            let tail = &rest[start..];
            let len = tail
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(tail.len());
            // `0x1f` and `16#ff` are numbers, not names.
            let in_number = rest[..start]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_digit() || c == '#');
            if !in_number {
                self.out.parameters.push(tail[..len].to_owned());
                self.out.evaluates = true;
            }
            rest = &tail[len..];
        }

        let bytes = text.as_bytes();
        self.out.assigns |= text.contains("++")
            || text.contains("--")
            || bytes.iter().enumerate().any(|(index, byte)| {
                *byte == b'='
                    && bytes.get(index + 1) != Some(&b'=')
                    && !matches!(
                        index.checked_sub(1).map(|before| bytes[before]),
                        Some(b'=' | b'!' | b'<' | b'>')
                    )
            });

        if text.contains('$') || text.contains('`') {
            self.out.evaluates = true;
            self.nested_word(text, Sink::Nowhere);
        }
    }
}

/// `${!x}` takes the value of `x` for a name, subscript included, and
/// `${x@P}` expands it as a prompt string, command substitutions included.
fn evaluates_its_value(expr: &ParameterExpr) -> bool {
    use ParameterExpr as P;
    match expr {
        P::Transform { indirect, op, .. } => {
            *indirect || matches!(op, word::ParameterTransformOp::PromptExpand)
        }
        P::Parameter { indirect, .. }
        | P::UseDefaultValues { indirect, .. }
        | P::AssignDefaultValues { indirect, .. }
        | P::IndicateErrorIfNullOrUnset { indirect, .. }
        | P::UseAlternativeValue { indirect, .. }
        | P::ParameterLength { indirect, .. }
        | P::RemoveSmallestSuffixPattern { indirect, .. }
        | P::RemoveLargestSuffixPattern { indirect, .. }
        | P::RemoveSmallestPrefixPattern { indirect, .. }
        | P::RemoveLargestPrefixPattern { indirect, .. }
        | P::Substring { indirect, .. }
        | P::UppercaseFirstChar { indirect, .. }
        | P::UppercasePattern { indirect, .. }
        | P::LowercaseFirstChar { indirect, .. }
        | P::LowercasePattern { indirect, .. }
        | P::ReplaceSubstring { indirect, .. } => *indirect,
        P::VariableNames { .. } | P::MemberKeys { .. } => false,
    }
}

fn tilde_text(tilde: &TildeExpr) -> String {
    match tilde {
        TildeExpr::Home => "~".to_owned(),
        TildeExpr::UserHome(user) => format!("~{user}"),
        TildeExpr::WorkingDir => "~+".to_owned(),
        TildeExpr::OldWorkingDir => "~-".to_owned(),
        TildeExpr::NthDirFromTopOfDirStack { n, .. } => format!("~+{n}"),
        TildeExpr::NthDirFromBottomOfDirStack { n } => format!("~-{n}"),
    }
}

/// Decodes the body of `$'...'`, so that `$'\x72\x6d'` is read as `rm`.
fn ansi_c(text: &str) -> String {
    let mut out: Vec<u8> = Vec::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let push = |out: &mut Vec<u8>, c: char| {
        let mut buffer = [0u8; 4];
        out.extend_from_slice(c.encode_utf8(&mut buffer).as_bytes());
    };
    while let Some(c) = chars.next() {
        if c != '\\' {
            push(&mut out, c);
            continue;
        }
        let Some(escape) = chars.next() else {
            out.push(b'\\');
            break;
        };
        match escape {
            'a' => out.push(0x07),
            'b' => out.push(0x08),
            'e' | 'E' => out.push(0x1b),
            'f' => out.push(0x0c),
            'n' => out.push(b'\n'),
            'r' => out.push(b'\r'),
            't' => out.push(b'\t'),
            'v' => out.push(0x0b),
            '\\' | '\'' | '"' | '?' => push(&mut out, escape),
            'x' => match digits(&mut chars, 16, 2) {
                Some(value) => out.push(value as u8),
                None => out.extend_from_slice(b"\\x"),
            },
            'u' | 'U' => {
                let width = if escape == 'u' { 4 } else { 8 };
                match digits(&mut chars, 16, width).and_then(char::from_u32) {
                    Some(decoded) => push(&mut out, decoded),
                    None => {
                        out.push(b'\\');
                        push(&mut out, escape);
                    }
                }
            }
            'c' => match chars.next() {
                Some(control) => out.push((control as u32 & 0x1f) as u8),
                None => out.extend_from_slice(b"\\c"),
            },
            '0'..='7' => {
                let mut value = escape.to_digit(8).unwrap_or(0);
                for _ in 0..2 {
                    match chars.peek().and_then(|next| next.to_digit(8)) {
                        Some(digit) => {
                            value = value * 8 + digit;
                            chars.next();
                        }
                        None => break,
                    }
                }
                out.push(value as u8);
            }
            other => {
                out.push(b'\\');
                push(&mut out, other);
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Reads up to `max` digits of the given radix; `None` when there is none.
fn digits(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    radix: u32,
    max: usize,
) -> Option<u32> {
    let mut value = None;
    for _ in 0..max {
        let Some(digit) = chars.peek().and_then(|next| next.to_digit(radix)) else {
            break;
        };
        value = Some(value.unwrap_or(0) * radix + digit);
        chars.next();
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word(raw: &str) -> Scan {
        scan(raw, &ParserOptions::default())
    }

    #[test]
    fn quotes_and_escapes_are_removed_from_fixed_words() {
        for (raw, value) in [
            ("shutdown", "shutdown"),
            ("'shutdown'", "shutdown"),
            ("s''hutdown", "shutdown"),
            ("\"shut\"down", "shutdown"),
            ("\\shutdown", "shutdown"),
            ("s\\hutdown", "shutdown"),
            ("$'\\x72\\x6d'", "rm"),
            ("$'\\162\\155'", "rm"),
            ("$'r\\u006d'", "rm"),
            ("~/.ssh/id_rsa", "~/.ssh/id_rsa"),
            ("of=/dev/sda", "of=/dev/sda"),
            ("\"a\\\"b\"", "a\"b"),
        ] {
            let scan = word(raw);
            assert_eq!(scan.arg.literal(), Some(value), "{raw}");
            assert!(scan.error.is_none(), "{raw}");
        }
    }

    #[test]
    fn a_word_with_an_expansion_is_computed_and_shown_by_name() {
        for (raw, shown, parameters) in [
            ("$HOME", "$HOME", vec!["HOME"]),
            ("${HOME}", "$HOME", vec!["HOME"]),
            ("\"$HOME\"/*", "$HOME/*", vec!["HOME"]),
            ("${X:-fallback}/.env", "$X/.env", vec!["X"]),
            ("${#MY_TOKEN}", "$MY_TOKEN", vec!["MY_TOKEN"]),
            ("${!TOKEN}", "$TOKEN", vec!["TOKEN"]),
            ("$1$?", "$1$?", vec![]),
            ("/dev/$D", "/dev/$D", vec!["D"]),
        ] {
            let scan = word(raw);
            assert_eq!(scan.arg.literal(), None, "{raw}");
            assert_eq!(scan.arg.shown, shown, "{raw}");
            assert_eq!(scan.parameters, parameters, "{raw}");
        }
    }

    #[test]
    fn command_substitutions_are_found_at_any_depth() {
        for (raw, code) in [
            ("$(echo x)", vec!["echo x"]),
            ("`echo x`", vec!["echo x"]),
            ("\"a $(b) `c`\"", vec!["b", "c"]),
            ("${x:-$(reboot)}", vec!["reboot"]),
            ("${x/a/$(reboot)}", vec!["reboot"]),
            ("${a[$(id -u)]}", vec!["id -u"]),
            ("$(( $(nproc) + 1 ))", vec!["nproc"]),
            ("${x:$(a):$(b)}", vec!["a", "b"]),
        ] {
            let scan = word(raw);
            assert_eq!(scan.code, code, "{raw}");
            assert!(!scan.arg.fixed, "{raw}");
        }
        assert!(word("$(echo x)").arg.substitution);
        assert!(!word("${x:-$(reboot)}").arg.fixed);
    }

    #[test]
    fn arithmetic_names_its_variables_and_its_assignments() {
        let read = word("$((API_KEY+1))");
        assert_eq!(read.parameters, ["API_KEY"]);
        assert!(!read.assigns);

        for assigning in ["$((x = 1))", "$((x+=2))", "$((i++))", "${x:=y}"] {
            assert!(word(assigning).assigns, "{assigning}");
        }
        for comparing in ["$((a == b))", "$((a != b))", "$((a <= b))", "$((a >= b))"] {
            assert!(!word(comparing).assigns, "{comparing}");
        }
        assert_eq!(word("$((0x1f + 16#ff + n))").parameters, ["n"]);
    }

    #[test]
    fn unquoted_pattern_characters_are_noticed() {
        assert!(word("*.rs").arg.glob);
        assert!(word("file?").arg.glob);
        assert!(!word("'*.rs'").arg.glob);
        assert!(!word("\"*\"").arg.glob);
        assert!(word("**/*(.)").arg.group);
        assert!(word("*(e:'touch x':)").arg.group);
        assert!(!word("'(x)'").arg.group);
    }

    #[test]
    fn a_here_document_body_expands_without_quote_removal() {
        let scan = scan_heredoc("it's $API_KEY and $(cat .env)\n", &ParserOptions::default());
        assert_eq!(scan.parameters, ["API_KEY"]);
        assert_eq!(scan.code, ["cat .env"]);
        assert!(scan.error.is_none());
    }

    #[test]
    fn brace_expressions_are_enumerated() {
        let options = ParserOptions::default();
        assert_eq!(
            brace_expand("/{bin,etc}", &options).unwrap(),
            ["/bin", "/etc"]
        );
        assert_eq!(
            brace_expand("{rm,-rf,/}", &options).unwrap(),
            ["rm", "-rf", "/"]
        );
        assert_eq!(
            brace_expand("x{1..3}{a,b}", &options).unwrap(),
            ["x1a", "x1b", "x2a", "x2b", "x3a", "x3b"]
        );
        assert_eq!(
            brace_expand("{03..01}", &options).unwrap(),
            ["03", "02", "01"]
        );
        assert_eq!(brace_expand("{a..c}", &options).unwrap(), ["a", "b", "c"]);
        for unchanged in ["plain", "{}", "{x}", "${HOME}", "'{a,b}'"] {
            assert_eq!(
                brace_expand(unchanged, &options).unwrap(),
                [unchanged],
                "{unchanged}"
            );
        }
    }

    #[test]
    fn a_brace_expression_too_large_to_enumerate_is_not_expanded() {
        let options = ParserOptions::default();
        assert_eq!(brace_expand("{1..100000}", &options), None);
        assert_eq!(
            brace_expand("{a,b}{c,d}{e,f}{g,h}{i,j}{k,l}{m,n}", &options),
            None
        );
    }

    #[test]
    fn expansions_nested_beyond_the_limit_are_reported() {
        let mut raw = String::from("x");
        for _ in 0..(MAX_WORD_DEPTH + 2) {
            raw = format!("${{a:-{raw}}}");
        }
        let scan = word(&raw);
        assert!(scan.error.is_some());
        assert!(!scan.arg.fixed);
    }
}
