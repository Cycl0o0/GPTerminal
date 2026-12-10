//! Alias expansion of a typed line, as text, before the engine sees it.
//!
//! bash expands aliases while it reads a line. The engine substitutes one
//! only when the command runs, and only as a list of plain words:
//! `alias l='ls | head'` passes `|` to `ls`, and an alias whose value
//! starts with another alias or ends in a blank does not work. So the typed
//! line is expanded here, inside command substitutions too.
//!
//! The engine's substitution stays on, because it reaches what this pass
//! never sees: the body of a function a startup file defined, an `eval`, a
//! sourced file. Two things keep it from expanding a word a second time. An
//! alias that only puts words after its own name (`ls='ls -G'`) is left to
//! the engine. And where the pass has to leave an alias name at the head of
//! a command (`ls='ls -G | less'` leaves `ls`), the alias is reported as
//! shadowed: the loop takes it out of the table while the line runs. A
//! quoted name (`\ls`) is how a user avoids an alias, and the engine would
//! substitute it all the same, so that alias is shadowed too.

use std::collections::HashMap;

use crate::engine::{Lexeme, Outline, Role, substitutions, tokenize};

/// An alias may expand to a line that names another alias, and so on. bash
/// stops only at an alias already being expanded; the depth limit guards
/// against pathological tables.
const MAX_DEPTH: usize = 32;

/// A typed line, ready for the engine.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Expansion {
    pub text: String,
    /// Aliases the engine must not apply while `text` runs.
    pub shadowed: Vec<String>,
}

/// Replaces the first word of every simple command by its alias value. The
/// value is expanded in turn, except for the alias itself; a value ending in
/// a blank makes the next word eligible too. Quoted and escaped words
/// (`\ls`, `'ls'`) are never alias names.
pub(crate) fn expand(line: &str, aliases: &HashMap<String, String>) -> Expansion {
    let mut pass = Pass::new(aliases, true);
    let text = pass.expand(line);
    Expansion {
        text,
        shadowed: pass.shadowed,
    }
}

/// The line with every alias written out, those left to the engine
/// included: what will run.
pub(crate) fn expand_fully(line: &str, aliases: &HashMap<String, String>) -> String {
    Pass::new(aliases, false).expand(line)
}

struct Pass<'a> {
    aliases: &'a HashMap<String, String>,
    /// Leave to the engine what it expands correctly by itself.
    defer: bool,
    /// How many aliases are being expanded where the engine sees an
    /// argument, not a command, and so expands nothing itself.
    arguments: usize,
    /// The aliases being expanded, outermost first.
    active: Vec<String>,
    shadowed: Vec<String>,
}

impl<'a> Pass<'a> {
    fn new(aliases: &'a HashMap<String, String>, defer: bool) -> Pass<'a> {
        Pass {
            aliases,
            defer,
            arguments: 0,
            active: Vec::new(),
            shadowed: Vec::new(),
        }
    }

    fn shadow(&mut self, name: &str) {
        if !self.shadowed.iter().any(|shadowed| shadowed == name) {
            self.shadowed.push(name.to_owned());
        }
    }

    fn expand(&mut self, line: &str) -> String {
        if self.aliases.is_empty() || self.active.len() >= MAX_DEPTH {
            return line.to_owned();
        }
        // Unfinished input does not tokenise; the engine reports it.
        let Some(tokens) = tokenize(line) else {
            return line.to_owned();
        };

        let mut expanded = String::with_capacity(line.len());
        let mut copied = 0;
        let mut outline = Outline::default();
        // The word follows an alias whose value ended in a blank. It is an
        // argument to the engine, which will not look it up.
        let mut after_blank = false;
        for token in &tokens {
            let role = outline.feed(token);
            // A here-document's body is not where its token says it is.
            let source = match line.get(token.start..token.end) {
                Some(source) if token.kind == Lexeme::Word && token.start >= copied => source,
                _ => continue,
            };
            let argument = std::mem::take(&mut after_blank);

            if role == Role::CommandName {
                if let Some(value) = self.aliases.get(source) {
                    if self.active.iter().any(|name| name == source) {
                        self.shadow(source);
                        continue;
                    }
                    let deferrable = self.defer && !argument && self.arguments == 0;
                    if deferrable && engine_expands(source, value) {
                        continue;
                    }
                    self.active.push(source.to_owned());
                    self.arguments += usize::from(argument);
                    let replacement = self.expand(value);
                    self.arguments -= usize::from(argument);
                    self.active.pop();

                    expanded.push_str(&line[copied..token.start]);
                    expanded.push_str(&replacement);
                    copied = token.end;
                    // `alias sudo='sudo '`: the word after it is looked up
                    // as well.
                    if value.ends_with([' ', '\t']) {
                        outline.expect_command();
                        after_blank = true;
                    }
                    continue;
                }
                let unquoted: String = source
                    .chars()
                    .filter(|c| !matches!(c, '\\' | '\'' | '"'))
                    .collect();
                if unquoted != source && self.aliases.contains_key(&unquoted) {
                    self.shadow(&unquoted);
                }
            }

            for inside in substitutions(source) {
                let command = &source[inside.clone()];
                let replacement = self.expand(command);
                if replacement != command {
                    expanded.push_str(&line[copied..token.start + inside.start]);
                    expanded.push_str(&replacement);
                    copied = token.start + inside.end;
                }
            }
        }
        expanded.push_str(&line[copied..]);
        expanded
    }
}

/// Whether the engine's own substitution gives what bash gives: the value
/// is the alias's name followed by plain words.
fn engine_expands(name: &str, value: &str) -> bool {
    !value.ends_with([' ', '\t'])
        && tokenize(value).is_some_and(|tokens| {
            tokens.first().is_some_and(|first| first.text == name)
                && tokens.iter().all(|token| token.kind == Lexeme::Word)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn text(line: &str, aliases: &HashMap<String, String>) -> String {
        expand(line, aliases).text
    }

    #[test]
    fn the_first_word_of_each_simple_command_is_expanded() {
        let aliases = table(&[("ll", "ls -l"), ("g", "git")]);
        for (line, expected) in [
            ("ll", "ls -l"),
            ("ll /tmp", "ls -l /tmp"),
            ("echo ll", "echo ll"),
            (
                "true && ll; g status | g log",
                "true && ls -l; git status | git log",
            ),
            ("(ll)", "(ls -l)"),
            ("if ll; then g st; fi", "if ls -l; then git st; fi"),
            ("FOO=1 ll", "FOO=1 ls -l"),
            ("! ll", "! ls -l"),
            ("for f in ll; do ll; done", "for f in ll; do ls -l; done"),
            ("g\nll", "git\nls -l"),
            ("f() { ll; }", "f() { ls -l; }"),
            ("function f { ll; }", "function f { ls -l; }"),
        ] {
            let expansion = expand(line, &aliases);
            assert_eq!(expansion.text, expected, "{line}");
            assert!(expansion.shadowed.is_empty(), "{line}");
        }
    }

    #[test]
    fn an_alias_may_hold_operators_and_other_aliases() {
        let aliases = table(&[
            ("pl", "echo a | tr a b"),
            ("a1", "a2 one"),
            ("a2", "echo two"),
            ("both", "a1 && pl"),
        ]);
        assert_eq!(text("pl", &aliases), "echo a | tr a b");
        assert_eq!(text("a1", &aliases), "echo two one");
        assert_eq!(text("both", &aliases), "echo two one && echo a | tr a b");
    }

    #[test]
    fn an_alias_that_adds_words_to_its_own_name_is_left_to_the_engine() {
        let aliases = table(&[("ls", "ls -G"), ("ll", "ls -l")]);
        assert_eq!(
            expand("ls /", &aliases),
            Expansion {
                text: String::from("ls /"),
                shadowed: vec![],
            }
        );
        // The engine finishes the job: `ls -l` becomes `ls -G -l`.
        assert_eq!(text("ll", &aliases), "ls -l");
        assert_eq!(expand_fully("ls /", &aliases), "ls -G /");
        assert_eq!(expand_fully("ll", &aliases), "ls -G -l");
    }

    #[test]
    fn an_alias_left_at_the_head_of_its_own_value_is_shadowed() {
        let aliases = table(&[("ls", "ls -G | less"), ("x", "y"), ("y", "x 1")]);
        assert_eq!(
            expand("ls /", &aliases),
            Expansion {
                text: String::from("ls -G | less /"),
                shadowed: vec![String::from("ls")],
            }
        );
        assert_eq!(
            expand("x", &aliases),
            Expansion {
                text: String::from("x 1"),
                shadowed: vec![String::from("x")],
            }
        );
    }

    #[test]
    fn a_value_ending_in_a_blank_exposes_the_next_word() {
        let aliases = table(&[
            ("sudo", "sudo "),
            ("ll", "ls -l"),
            ("nb", "nice"),
            ("ls", "ls -G"),
        ]);
        // The blank that ends the value stays, next to the one that was
        // typed. The engine does not look at an argument, so `ls` is
        // written out here.
        assert_eq!(text("sudo ll /root", &aliases), "sudo  ls -G -l /root");
        assert_eq!(text("sudo ls", &aliases), "sudo  ls -G");
        assert_eq!(text("nb ll", &aliases), "nice ll");
    }

    #[test]
    fn quoted_words_targets_and_patterns_are_left_alone() {
        let aliases = table(&[("ll", "ls -l"), ("out", "nope"), ("b", "nope")]);
        for line in [
            "echo hi > out",
            "cat < out",
            "case $x in a) echo 1;; b) echo 2;; esac",
            "case b in a|b) echo hit;; esac",
            "case ll in (ll) echo matched;; esac",
            "arr=(ll two); echo ${arr[0]}",
            "(( b = 5 ))",
            "for ((b=0;b<3;b++)); do echo; done",
            "[[ -n x && b ]]",
        ] {
            assert_eq!(text(line, &aliases), line, "{line}");
        }
        assert_eq!(text("> out ll", &aliases), "> out ls -l");
    }

    #[test]
    fn a_quoted_alias_name_is_kept_and_its_alias_shadowed() {
        let aliases = table(&[("ll", "ls -l")]);
        for line in ["\\ll", "'ll'", "\"ll\"", "l\\l -a"] {
            assert_eq!(
                expand(line, &aliases),
                Expansion {
                    text: line.to_owned(),
                    shadowed: vec![String::from("ll")],
                }
            );
        }
    }

    #[test]
    fn substitutions_are_expanded_inside_words() {
        let aliases = table(&[("ll", "echo LL")]);
        for (line, expected) in [
            ("echo $(ll x)", "echo $(echo LL x)"),
            ("echo \"$(ll inner)\"", "echo \"$(echo LL inner)\""),
            ("echo `ll bt`", "echo `echo LL bt`"),
            (
                "x=$(ll) y=$(echo $(ll))",
                "x=$(echo LL) y=$(echo $(echo LL))",
            ),
            ("cat <(ll p)", "cat <(echo LL p)"),
            ("echo '$(ll)'", "echo '$(ll)'"),
        ] {
            assert_eq!(text(line, &aliases), expected, "{line}");
        }
    }

    #[test]
    fn unfinished_input_is_passed_through() {
        let aliases = table(&[("ll", "ls -l")]);
        assert_eq!(text("ll 'open", &aliases), "ll 'open");
    }

    #[test]
    fn a_here_document_body_is_not_expanded() {
        let aliases = table(&[("ll", "ls -l"), ("cat", "cat -n")]);
        assert_eq!(
            text("cat <<EOF\nll\nEOF\n", &aliases),
            "cat <<EOF\nll\nEOF\n"
        );
    }
}
