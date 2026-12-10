//! The local command policy: a command line goes in, a [`Verdict`] comes out.
//!
//! Nothing here asks a model, reads the environment or touches the file
//! system: the same line always gets the same verdict. A POSIX line is
//! parsed into a syntax tree and every command the tree can reach is judged,
//! including the ones hidden in substitutions, wrappers such as `sudo` and
//! `env`, and command strings handed to `sh -c`, `eval` or `ssh`. Whatever
//! the parser or the walker does not understand needs confirmation: a line
//! is never allowed because it could not be read.
//!
//! PowerShell and cmd lines are not parsed. A short rule set refuses the
//! clearly destructive forms, a short list of inspection commands is marked
//! read-only, and everything else needs confirmation.

use brush_parser::{ParserOptions, Token, TokenizerError};

use crate::decision::{Decision, Dialect, Verdict};

mod cd;
mod command;
mod inspect;
mod options;
mod paths;
mod rules;
mod walk;
mod windows;
mod word;

#[cfg(test)]
mod tests;

pub(crate) use cd::{CdTarget, plain_cd};

/// The reason prefix 3.3 used for a line it could not parse.
const UNPARSEABLE: &str = "unparseable shell, manual review required";

/// What is said of source that nests further than the policy follows it.
const TOO_DEEP: &str = "commands nest too deeply to analyse";

/// The same, for the expansions inside one word.
const WORD_TOO_DEEP: &str = "expansions nest too deeply to analyse";

/// What is said of source the parser panicked on.
const PARSER_FAILED: &str = "the parser failed on this input";

/// How deep compound commands may nest in one piece of source. The parser
/// recurses once per level, with frames of some twenty kilobytes each in an
/// unoptimised build, and a stack that overflows aborts the process: no
/// verdict, no way to catch it. Real command lines stay in single digits.
const MAX_NESTING: usize = 16;

/// How many `!`, `&&` and `||` one `[[ ... ]]` may hold. Each makes the
/// parser, and then the tree it builds, one level deeper.
const MAX_TEST_OPERATORS: usize = 32;

/// Classifies command lines for one kind of interpreter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    dialect: Dialect,
    relaxed: bool,
}

impl Policy {
    pub const fn new(dialect: Dialect) -> Self {
        Policy {
            dialect,
            relaxed: false,
        }
    }

    /// The `GPTERMINAL_EXEC_POLICY=0` switch: a line that would need
    /// confirmation is reported as allowed, with its reasons kept. Denials
    /// are not affected, and no line becomes read-only by it.
    pub const fn relaxed(mut self, relaxed: bool) -> Self {
        self.relaxed = relaxed;
        self
    }

    pub const fn dialect(&self) -> Dialect {
        self.dialect
    }

    pub fn classify(&self, line: &str) -> Verdict {
        let findings = match self.dialect {
            Dialect::Posix => posix(line),
            Dialect::PowerShell | Dialect::Cmd => {
                let mut findings = Findings::default();
                windows::judge(line, self.dialect, 0, &mut findings);
                findings
            }
        };
        let verdict = Verdict::new(
            line,
            self.dialect,
            findings.decision,
            findings.reasons,
            findings.read_only,
        )
        .naming(findings.outside);
        if self.relaxed {
            verdict.relaxed()
        } else {
            verdict
        }
    }
}

/// Classifies a line written for a POSIX shell, with nothing relaxed.
pub fn classify(line: &str) -> Verdict {
    Policy::new(Dialect::Posix).classify(line)
}

fn posix(line: &str) -> Findings {
    posix_at_depth(line, 0)
}

/// Judges POSIX source found `depth` levels inside a line of another
/// grammar (`wsl ...`, `bash -c ...` under PowerShell or cmd).
fn posix_at_depth(line: &str, depth: usize) -> Findings {
    let options = ParserOptions::default();
    let mut walker = walk::Walker::at_depth(&options, depth);
    walker.read(line, &walk::Feed::Unknown);
    walker.findings
}

/// Why a piece of source has no syntax tree.
enum Unread {
    /// It nests further than may be parsed on any stack. The text says
    /// what nests: commands, or the expansions of a word.
    TooDeep(&'static str),
    /// It does not parse; the text is what to show after the 3.3 prefix.
    Unparseable(String),
}

/// Parses shell source, refusing what nests too deeply to be parsed on any
/// stack.
fn parse(code: &str, options: &ParserOptions) -> Result<brush_parser::ast::Program, Unread> {
    let unparseable = |error: &dyn std::fmt::Display| Unread::Unparseable(error.to_string());
    let parsed = guarded(|| {
        let tokens = brush_parser::uncached_tokenize_str(code, &options.tokenizer_options())
            .map_err(|error| match error {
                TokenizerError::ExpansionNestingTooDeep => Unread::TooDeep(WORD_TOO_DEEP),
                error => unparseable(&error),
            })?;
        if nests_too_deeply(&tokens) {
            return Err(Unread::TooDeep(TOO_DEEP));
        }
        brush_parser::parse_tokens(&tokens, options).map_err(|error| unparseable(&error))
    });
    parsed.unwrap_or_else(|| Err(unparseable(&PARSER_FAILED)))
}

/// Runs a piece of the parser crate; `None` when it panicked. The crate
/// does not promise that no input makes it panic, and a line it chokes on
/// has to end in a confirmation like any other it cannot read, not take
/// the caller down.
fn guarded<T>(read: impl FnOnce() -> T + std::panic::UnwindSafe) -> Option<T> {
    std::panic::catch_unwind(read).ok()
}

/// What opens a level of nesting in a token stream.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Opener {
    Paren,
    Brace,
    If,
    Loop,
    Case,
    /// `coproc` takes a command and has no closing word.
    Unclosed,
}

/// Whether the tokens nest further than the parser may be asked to follow.
///
/// The count may be too high and must never be too low: too high costs a
/// confirmation, too low could cost the process. So a word that opens a
/// construct counts wherever it stands (`echo if` included), while a word
/// that closes one counts only where the grammar reads it as such, at the
/// start of a command, and only against the innermost opener. `echo done`
/// inside a loop closes nothing, and neither do the operand `done` of
/// `[[ x && done ]]` or the pattern `esac` of `case x in a|esac)`.
fn nests_too_deeply(tokens: &[Token]) -> bool {
    fn close(open: &mut Vec<Opener>, opener: Opener) {
        if open.last() == Some(&opener) {
            open.pop();
        }
    }

    let mut open: Vec<Opener> = Vec::new();
    // Operators seen since the `[[` being read, when one is.
    let mut test_operators: Option<usize> = None;
    // The next word starts a command: it follows a control operator, a
    // newline or a reserved word.
    let mut starts_command = true;
    for (index, token) in tokens.iter().enumerate() {
        match token {
            Token::Operator(operator, _) => {
                match operator.as_str() {
                    "(" => open.push(Opener::Paren),
                    // After a `case` pattern this one closes nothing.
                    ")" => close(&mut open, Opener::Paren),
                    "&&" | "||" => {
                        if let Some(count) = &mut test_operators {
                            *count += 1;
                        }
                    }
                    _ => {}
                }
                // What follows a redirection operator is its target.
                starts_command = !operator.starts_with(['<', '>']) && !operator.ends_with('>');
            }
            Token::Word(word, _) => {
                let word = word.as_str();
                starts_command = match word {
                    "{" => {
                        open.push(Opener::Brace);
                        true
                    }
                    "if" => {
                        open.push(Opener::If);
                        true
                    }
                    "while" | "until" => {
                        open.push(Opener::Loop);
                        true
                    }
                    // A name follows, not a command.
                    "for" | "select" => {
                        open.push(Opener::Loop);
                        false
                    }
                    "case" => {
                        open.push(Opener::Case);
                        false
                    }
                    "coproc" => {
                        open.push(Opener::Unclosed);
                        true
                    }
                    "}" | "fi" | "done" if starts_command && test_operators.is_none() => {
                        let opener = match word {
                            "}" => Opener::Brace,
                            "fi" => Opener::If,
                            _ => Opener::Loop,
                        };
                        close(&mut open, opener);
                        true
                    }
                    "esac" if starts_command && test_operators.is_none() => {
                        let is_pattern = starts_case_pattern(&tokens[index + 1..]);
                        if !is_pattern {
                            close(&mut open, Opener::Case);
                        }
                        !is_pattern
                    }
                    "then" | "else" | "elif" | "do" | "time" => starts_command,
                    "!" => {
                        if let Some(count) = &mut test_operators {
                            *count += 1;
                        }
                        starts_command
                    }
                    "[[" => {
                        test_operators = Some(0);
                        false
                    }
                    "]]" => {
                        test_operators = None;
                        false
                    }
                    _ => false,
                };
            }
        }
        if open.len() > MAX_NESTING || test_operators.is_some_and(|n| n > MAX_TEST_OPERATORS) {
            return true;
        }
    }
    false
}

/// Whether the tokens after a word make that word a pattern of a `case`
/// clause: any number of `| word`, then `)`. An `esac` there closes
/// nothing. `( case ... esac | cat )` reads the same and is taken for a
/// pattern too, which only makes the count too high.
fn starts_case_pattern(after: &[Token]) -> bool {
    // Longer lists than this are taken for patterns unread.
    const MAX_ALTERNATIVES: usize = 32;
    let mut after = after.iter();
    for _ in 0..MAX_ALTERNATIVES {
        match after.next() {
            Some(Token::Operator(operator, _)) if operator == ")" => return true,
            Some(Token::Operator(operator, _)) if operator == "|" => {
                if !matches!(after.next(), Some(Token::Word(..))) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

fn unparseable(error: &dyn std::fmt::Display) -> String {
    format!("{UNPARSEABLE}: {error}")
}

/// What has been established about a line so far. Decisions only tighten,
/// and the proof that a line merely inspects state only ever gets lost.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Findings {
    decision: Decision,
    reasons: Vec<String>,
    read_only: bool,
    /// Paths the line reads, writes, deletes or moves to that leave the
    /// working directory, as written.
    outside: Vec<String>,
}

impl Default for Findings {
    fn default() -> Self {
        Findings {
            decision: Decision::Allowed,
            reasons: Vec::new(),
            read_only: true,
            outside: Vec::new(),
        }
    }
}

impl Findings {
    fn confirm(&mut self, reason: impl Into<String>) {
        self.add(Decision::NeedsConfirm, reason.into());
    }

    fn deny(&mut self, reason: impl Into<String>) {
        self.add(Decision::Denied, reason.into());
    }

    /// Refuses a line that nests further than it is followed. What lies
    /// past the limit was not read, and it may be a command that is denied:
    /// asking for a confirmation would let `--yes` and every mode that
    /// approves by itself run it unseen.
    fn too_deep(&mut self, what: &str) {
        self.deny(what);
    }

    /// Records that something in the line may change state.
    fn mutates(&mut self) {
        self.read_only = false;
    }

    fn add(&mut self, decision: Decision, reason: String) {
        self.tighten(decision);
        self.read_only = false;
        if !self.reasons.contains(&reason) {
            self.reasons.push(reason);
        }
    }

    fn tighten(&mut self, decision: Decision) {
        let strictness = |decision| match decision {
            Decision::Allowed => 0,
            Decision::NeedsConfirm => 1,
            Decision::Denied => 2,
        };
        if strictness(decision) > strictness(self.decision) {
            self.decision = decision;
        }
    }

    fn absorb(&mut self, other: Findings) {
        self.tighten(other.decision);
        self.read_only &= other.read_only;
        for reason in other.reasons {
            if !self.reasons.contains(&reason) {
                self.reasons.push(reason);
            }
        }
        for path in other.outside {
            if !self.outside.contains(&path) {
                self.outside.push(path);
            }
        }
    }
}
