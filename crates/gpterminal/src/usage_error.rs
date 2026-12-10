//! A mistake on the command line, said once: what is wrong and the one next
//! step. clap's own report repeats the usage block and a help line under
//! every error; this reads the same facts out of the error and puts them in
//! the error block every other failure uses. Exit status 2.

use std::error::Error as _;

use clap::ArgAction;
use clap::error::{ContextKind, ContextValue, ErrorKind};
use gpterminal_core::Failure;
use gpterminal_core::suggest::closest;
use gpterminal_core::system::single_spaced;

use crate::cli::SWITCH_VALUE;

/// The failure for a command line clap rejected. `tree` is the tree the line
/// was read with: it says which names were on offer and what the command
/// that rejected the line takes.
pub fn failure_of(tree: &clap::Command, error: &clap::Error) -> Failure {
    let command = command_path(error);
    let rejected_by = subcommand_at(tree, &command);
    // clap names the command in the usage line it attaches; where it attaches
    // none, there is no command to point at.
    let help = error
        .get(ContextKind::Usage)
        .map(|_| format!("see `{command} --help`"));
    let (message, hint) = match error.kind() {
        ErrorKind::InvalidSubcommand => {
            let name = text(error, ContextKind::InvalidSubcommand).unwrap_or_default();
            let message = if command.contains(' ') {
                format!("unknown command {name:?} for `{command}`")
            } else {
                format!("unknown command {name:?}")
            };
            // clap lists its suggestions from the least to the most similar.
            // It scores by similarity and finds nothing for a short name
            // with two letters swapped (`fxi`), which is the commonest slip.
            let close = list(error, ContextKind::SuggestedSubcommand)
                .pop()
                .or_else(|| rejected_by.and_then(|parent| closest_command(parent, &name)));
            let hint = match close {
                Some(close) => {
                    format!("did you mean `{close}`? `{command} --help` lists the commands")
                }
                None => format!("`{command} --help` lists the commands"),
            };
            (message, Some(hint))
        }
        ErrorKind::UnknownArgument => {
            let argument = text(error, ContextKind::InvalidArg).unwrap_or_default();
            let message = if argument.starts_with('-') {
                format!("unknown option `{argument}` for `{command}`")
            } else {
                format!("unexpected argument {argument:?} for `{command}`")
            };
            // clap adds its advice about `--` wherever the command has a
            // positional. It helps only where several words of text are
            // taken: a shell name or a session name is not going to start
            // with a dash.
            let could_be_text = argument.starts_with('-')
                && error.get(ContextKind::Suggested).is_some()
                && rejected_by.is_some_and(takes_words);
            let hint = match list(error, ContextKind::SuggestedArg).last() {
                Some(close) => Some(format!("did you mean `{close}`?")),
                None if could_be_text => Some(format!(
                    "put `--` before text that starts with a dash: `{command} -- {argument} ...`"
                )),
                None => help,
            };
            (message, hint)
        }
        ErrorKind::MissingRequiredArgument => {
            let missing = list(error, ContextKind::InvalidArg).join(", ");
            (
                format!("missing {missing} for `{command}`"),
                usage(error).or(help),
            )
        }
        ErrorKind::MissingSubcommand => {
            let wanted = rejected_by
                .and_then(clap::Command::get_subcommand_value_name)
                .unwrap_or("COMMAND");
            (
                format!("missing <{wanted}> for `{command}`"),
                usage(error).or(help),
            )
        }
        ErrorKind::InvalidValue => {
            let argument = text(error, ContextKind::InvalidArg).unwrap_or_default();
            let value = text(error, ContextKind::InvalidValue).unwrap_or_default();
            if value.is_empty() {
                (format!("{argument} needs a value"), help)
            } else {
                let valid = list(error, ContextKind::ValidValue);
                let hint = if valid.is_empty() {
                    help
                } else {
                    Some(format!("possible values: {}", valid.join(", ")))
                };
                (format!("invalid value {value:?} for {argument}"), hint)
            }
        }
        ErrorKind::ValueValidation => {
            let argument = text(error, ContextKind::InvalidArg).unwrap_or_default();
            let value = text(error, ContextKind::InvalidValue).unwrap_or_default();
            let message = match error.source() {
                Some(reason) => format!("invalid value {value:?} for {argument}: {reason}"),
                None => format!("invalid value {value:?} for {argument}"),
            };
            (message, help)
        }
        ErrorKind::ArgumentConflict => {
            // Where a command takes either options or a subcommand, clap
            // names the subcommand that came after an option, not an
            // argument.
            let subject = text(error, ContextKind::InvalidArg).or_else(|| {
                text(error, ContextKind::InvalidSubcommand).map(|name| format!("`{name}`"))
            });
            let others = list(error, ContextKind::PriorArg);
            let message = match (subject, others.is_empty()) {
                (Some(subject), false) => {
                    format!("{subject} cannot be used with {}", others.join(", "))
                }
                (Some(subject), true) => {
                    format!("{subject} cannot be used with the other arguments given")
                }
                (None, _) => first_paragraph(error),
            };
            (message, help)
        }
        _ => (first_paragraph(error), help),
    };
    // A switch is named as help names it, without the value the reading
    // tree lets it carry.
    let failure = Failure::usage(message.replace(SWITCH_VALUE, ""));
    match hint {
        Some(hint) => failure.with_hint(hint.replace(SWITCH_VALUE, "")),
        None => failure,
    }
}

/// The name that was typed, when `error` says that there is no such
/// top-level command.
pub fn unknown_top_level_command(error: &clap::Error) -> Option<String> {
    let top_level =
        error.kind() == ErrorKind::InvalidSubcommand && !command_path(error).contains(' ');
    top_level
        .then(|| text(error, ContextKind::InvalidSubcommand))
        .flatten()
}

/// `gpterminal config` out of `Usage: gpterminal config [OPTIONS] <COMMAND>`.
fn command_path(error: &clap::Error) -> String {
    let usage = text(error, ContextKind::Usage).unwrap_or_default();
    let path: Vec<&str> = usage
        .split_whitespace()
        .skip_while(|word| word.ends_with(':'))
        .take_while(|word| !word.starts_with(['[', '<', '-']))
        .collect();
    if path.is_empty() {
        gpterminal_core::integration::BINARY.to_string()
    } else {
        path.join(" ")
    }
}

/// The command of `tree` that `path` (program name first) leads to.
fn subcommand_at<'t>(tree: &'t clap::Command, path: &str) -> Option<&'t clap::Command> {
    path.split_whitespace()
        .skip(1)
        .try_fold(tree, |command, name| command.find_subcommand(name))
}

/// Whether `command` takes several words of text or paths, one of which may
/// start with a dash. A command that takes everything after its first word
/// literally never rejects such a word, so it is not counted.
fn takes_words(command: &clap::Command) -> bool {
    command.get_positionals().any(|positional| {
        matches!(positional.get_action(), ArgAction::Append)
            && !positional.is_trailing_var_arg_set()
    })
}

/// The command of `parent` that `typed` most likely stands for, among its
/// visible names and aliases.
fn closest_command(parent: &clap::Command, typed: &str) -> Option<String> {
    let names = parent
        .get_subcommands()
        .filter(|command| !command.is_hide_set())
        .flat_map(clap::Command::get_name_and_visible_aliases);
    closest(names, typed).map(str::to_string)
}

fn text(error: &clap::Error, kind: ContextKind) -> Option<String> {
    list(error, kind).into_iter().next()
}

/// A context value as plain strings, whichever shape clap stored it in.
fn list(error: &clap::Error, kind: ContextKind) -> Vec<String> {
    match error.get(kind) {
        Some(ContextValue::String(value)) => vec![value.clone()],
        Some(ContextValue::Strings(values)) => values.clone(),
        Some(ContextValue::StyledStr(value)) => vec![value.to_string()],
        Some(ContextValue::StyledStrs(values)) => values.iter().map(ToString::to_string).collect(),
        Some(ContextValue::Number(value)) => vec![value.to_string()],
        _ => Vec::new(),
    }
}

/// The usage line of the command that rejected the line, as a hint.
fn usage(error: &clap::Error) -> Option<String> {
    text(error, ContextKind::Usage)
        .map(|usage| single_spaced(&usage).replacen("Usage:", "usage:", 1))
}

/// What clap says about the error, without its `error:` label, usage block
/// and help line: the wording for the kinds this module does not rephrase.
fn first_paragraph(error: &clap::Error) -> String {
    let rendered = error.render().to_string();
    let paragraph: Vec<&str> = rendered
        .lines()
        .take_while(|line| !line.trim().is_empty())
        .map(str::trim)
        .collect();
    let message = paragraph.join(" ");
    message
        .strip_prefix("Error: ")
        .unwrap_or(&message)
        .to_string()
}

#[cfg(test)]
mod tests {
    use clap::{Arg, Command};

    use super::*;

    fn rejected(tree: &mut Command, line: &[&str]) -> Failure {
        let error = tree
            .try_get_matches_from_mut(line)
            .expect_err("the line is rejected");
        failure_of(tree, &error)
    }

    fn tree() -> Command {
        Command::new("gpterminal")
            .subcommand(Command::new("fix").visible_alias("fuck"))
            .subcommand(Command::new("run"))
            .subcommand(Command::new("review"))
            .subcommand(Command::new("__complete").hide(true))
            .subcommand(Command::new("vibe").arg(Arg::new("description").action(ArgAction::Append)))
            .subcommand(Command::new("init").arg(Arg::new("shell").required(true)))
            .subcommand(
                Command::new("shell")
                    .args_conflicts_with_subcommands(true)
                    .arg(Arg::new("login").long("login").action(ArgAction::SetTrue))
                    .subcommand(Command::new("status")),
            )
            .subcommand(
                Command::new("pick")
                    .subcommand_required(true)
                    .subcommand_value_name("NAME")
                    .subcommand(Command::new("one")),
            )
    }

    #[test]
    fn a_short_name_with_swapped_letters_gets_its_closest_match() {
        let mut tree = tree();
        for (typed, meant) in [("fxi", "fix"), ("rnu", "run"), ("fcuk", "fuck")] {
            let failure = rejected(&mut tree, &["gpterminal", typed]);
            assert_eq!(failure.message(), format!("unknown command {typed:?}"));
            assert_eq!(
                failure.hint(),
                Some(
                    format!("did you mean `{meant}`? `gpterminal --help` lists the commands")
                        .as_str()
                ),
                "{typed}"
            );
        }
    }

    #[test]
    fn nothing_is_suggested_for_a_name_that_resembles_no_command() {
        let mut tree = tree();
        // Two edits from `run` would be every two-letter word.
        for typed in ["zz", "qqq"] {
            let failure = rejected(&mut tree, &["gpterminal", typed]);
            assert_eq!(
                failure.hint(),
                Some("`gpterminal --help` lists the commands"),
                "{typed}"
            );
        }
    }

    #[test]
    fn the_separator_is_advised_only_where_words_of_text_are_taken() {
        let mut tree = tree();
        let text = rejected(&mut tree, &["gpterminal", "vibe", "--force", "x"]);
        assert_eq!(
            text.hint(),
            Some("put `--` before text that starts with a dash: `gpterminal vibe -- --force ...`")
        );
        let name = rejected(&mut tree, &["gpterminal", "init", "--zsh"]);
        assert_eq!(
            name.message(),
            "unknown option `--zsh` for `gpterminal init`"
        );
        assert_eq!(name.hint(), Some("see `gpterminal init --help`"));
    }

    #[test]
    fn a_subcommand_after_an_option_that_excludes_it_is_named() {
        let mut tree = tree();
        let failure = rejected(&mut tree, &["gpterminal", "shell", "--login", "status"]);
        assert_eq!(failure.message(), "`status` cannot be used with --login");
        assert_eq!(failure.hint(), Some("see `gpterminal shell --help`"));
    }

    #[test]
    fn a_missing_subcommand_is_asked_for_by_its_placeholder() {
        let mut tree = tree();
        let failure = rejected(&mut tree, &["gpterminal", "pick"]);
        assert_eq!(failure.message(), "missing <NAME> for `gpterminal pick`");
        assert_eq!(failure.hint(), Some("usage: gpterminal pick <NAME>"));
    }
}
