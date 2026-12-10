//! Command-line options read the way `getopt` reads them: short options
//! cluster, a long option is matched by its name or any abbreviation of it,
//! and `--` ends them. 3.3 looked for letters anywhere in any word that
//! started with a dash, which found `-r` in `--force` and options after
//! `--`.

use super::word::Arg;

/// Which options of a command take a value, so that the value is not taken
/// for an operand.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Spec {
    /// Short options whose value is the rest of the word or the next word.
    pub short: &'static str,
    /// Long options whose value is the next word. `--name=value` needs no
    /// entry.
    pub long: &'static [&'static str],
}

#[derive(Debug, Default)]
pub(super) struct Parsed<'a> {
    short: Vec<char>,
    long: Vec<String>,
    values: Vec<(String, Arg)>,
    /// Everything that is not an option, in order.
    pub operands: Vec<&'a Arg>,
}

/// Whether `given` is `name` or an abbreviation of it. `getopt_long` and
/// git take any prefix that fits one option only: `rm --rec` is
/// `rm --recursive`. A prefix that fits several is refused by the program,
/// so reading it as each of them errs on the side of what could run.
pub(super) fn abbreviates(given: &str, name: &str) -> bool {
    !given.is_empty() && name.starts_with(given)
}

impl Parsed<'_> {
    /// Whether any of these options was given: each character of `short`,
    /// each name in `long`, abbreviated or not.
    pub fn has(&self, short: &str, long: &[&str]) -> bool {
        let named = |given: &str| long.iter().any(|name| abbreviates(given, name));
        self.short.iter().any(|flag| short.contains(*flag))
            || self.long.iter().any(|name| named(name))
            // A one-letter name here is a short option with its value.
            || self
                .values
                .iter()
                .any(|(name, _)| name.chars().count() > 1 && named(name))
    }

    /// The values given to an option, under its short or its long name.
    pub fn values<'s>(&'s self, short: char, long: &'s str) -> impl Iterator<Item = &'s Arg> {
        self.values
            .iter()
            .filter(move |(name, _)| {
                let mut letters = name.chars();
                match (letters.next(), letters.next()) {
                    (Some(letter), None) => letter == short,
                    _ => abbreviates(name, long),
                }
            })
            .map(|(_, value)| value)
    }
}

pub(super) fn parse<'a>(args: &'a [Arg], spec: Spec) -> Parsed<'a> {
    let mut parsed = Parsed::default();
    let mut words = args.iter();
    let mut options_ended = false;
    while let Some(arg) = words.next() {
        let text = match arg.literal() {
            Some(text) if !options_ended => text,
            // A word computed at run time is counted as an operand: the
            // rules that care treat an operand they cannot read with
            // suspicion, and an option they cannot see is not assumed.
            _ => {
                parsed.operands.push(arg);
                continue;
            }
        };
        if text == "--" {
            options_ended = true;
        } else if let Some(long) = text.strip_prefix("--") {
            match long.split_once('=') {
                Some((name, value)) => parsed.values.push((name.to_owned(), Arg::fixed(value))),
                None if spec.long.iter().any(|name| abbreviates(long, name)) => {
                    if let Some(value) = words.next() {
                        parsed.values.push((long.to_owned(), value.clone()));
                    }
                }
                None => parsed.long.push(long.to_owned()),
            }
        } else if text.len() > 1 && text.starts_with('-') {
            let cluster = &text[1..];
            for (index, flag) in cluster.char_indices() {
                if !spec.short.contains(flag) {
                    parsed.short.push(flag);
                    continue;
                }
                let attached = &cluster[index + flag.len_utf8()..];
                let value = if attached.is_empty() {
                    words.next().cloned()
                } else {
                    Some(Arg::fixed(attached))
                };
                if let Some(value) = value {
                    parsed.values.push((flag.to_string(), value));
                }
                break;
            }
        } else {
            parsed.operands.push(arg);
        }
    }
    parsed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(words: &[&str]) -> Vec<Arg> {
        words.iter().map(|word| Arg::fixed(*word)).collect()
    }

    fn operands(parsed: &Parsed<'_>) -> Vec<String> {
        parsed
            .operands
            .iter()
            .map(|arg| arg.shown.clone())
            .collect()
    }

    #[test]
    fn short_options_cluster_and_long_options_match_by_name() {
        let words = args(&["-rf", "--verbose", "dir"]);
        let parsed = parse(&words, Spec::default());
        assert!(parsed.has("r", &[]));
        assert!(parsed.has("f", &["force"]));
        assert!(parsed.has("", &["verbose"]));
        assert!(!parsed.has("v", &["recursive"]));
        assert_eq!(operands(&parsed), ["dir"]);

        // `--force` holds an `r`, an `f` and an `o`; none of them is a flag.
        let words = args(&["--force", "x"]);
        let parsed = parse(&words, Spec::default());
        assert!(!parsed.has("rfo", &[]));
        assert!(parsed.has("", &["force"]));
    }

    #[test]
    fn a_long_option_may_be_abbreviated() {
        let words = args(&["--rec", "--fo", "--dry", "x"]);
        let parsed = parse(&words, Spec::default());
        assert!(parsed.has("", &["recursive"]));
        assert!(parsed.has("", &["force"]));
        assert!(parsed.has("", &["dry-run"]));
        assert!(!parsed.has("", &["verbose", "re"]));
        assert_eq!(operands(&parsed), ["x"]);

        let spec = Spec {
            short: "t",
            long: &["target-directory"],
        };
        for words in [
            vec!["--target", "dir", "a"],
            vec!["--target-dir=dir", "a"],
            vec!["-t", "dir", "a"],
        ] {
            let words = args(&words);
            let parsed = parse(&words, spec);
            assert_eq!(operands(&parsed), ["a"], "{words:?}");
            let values: Vec<_> = parsed
                .values('t', "target-directory")
                .map(|value| &value.shown)
                .collect();
            assert_eq!(values, ["dir"], "{words:?}");
        }
        // The value of a short option is not a long option of that letter.
        let words = args(&["-t", "dir"]);
        assert!(!parse(&words, spec).has("", &["target-directory", "t"]));
    }

    #[test]
    fn a_double_dash_ends_the_options() {
        let words = args(&["--", "-rf", "--force"]);
        let parsed = parse(&words, Spec::default());
        assert!(!parsed.has("rf", &["force"]));
        assert_eq!(operands(&parsed), ["-rf", "--force"]);
    }

    #[test]
    fn a_lone_dash_is_an_operand() {
        let words = args(&["-", "x"]);
        assert_eq!(operands(&parse(&words, Spec::default())), ["-", "x"]);
    }

    #[test]
    fn option_values_are_not_operands() {
        let spec = Spec {
            short: "o",
            long: &["output"],
        };
        for words in [
            vec!["-o", "out", "in"],
            vec!["-oout", "in"],
            vec!["-so", "out", "in"],
            vec!["--output", "out", "in"],
            vec!["--output=out", "in"],
        ] {
            let words = args(&words);
            let parsed = parse(&words, spec);
            assert_eq!(operands(&parsed), ["in"], "{words:?}");
            let values: Vec<_> = parsed.values('o', "output").map(|v| &v.shown).collect();
            assert_eq!(values, ["out"], "{words:?}");
            assert!(parsed.has("", &["output"]) || parsed.values('o', "").count() == 1);
        }
    }

    #[test]
    fn a_word_computed_at_run_time_is_an_operand() {
        let words = vec![Arg::fixed("-r"), Arg::computed("$FLAGS"), Arg::fixed("x")];
        let parsed = parse(&words, Spec::default());
        assert!(parsed.has("r", &[]));
        assert_eq!(operands(&parsed), ["$FLAGS", "x"]);
    }
}
