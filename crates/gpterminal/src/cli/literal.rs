//! Commands whose arguments are never options.
//!
//! `suggest` receives a shell's edit buffer, and the completion shim the
//! words of a command line. Whatever they hold (`--help`, `--model`, `-V`)
//! is data. clap has no switch for "nothing after this subcommand is an
//! option", so the argument list gets a `--` right after the subcommand
//! before clap sees it.

use std::ffi::{OsStr, OsString};

use super::{complete, suggest};

const LITERAL_COMMANDS: [&str; 3] = [
    suggest::NAME,
    complete::WITH_DESCRIPTIONS,
    complete::WITHOUT_DESCRIPTIONS,
];

/// Returns `args` (program name first) with `--` inserted after the
/// subcommand when it is one whose arguments are taken literally.
pub fn protect(root: &clap::Command, mut args: Vec<OsString>) -> Vec<OsString> {
    if let Some(index) = subcommand_index(root, &args)
        && LITERAL_COMMANDS.iter().any(|name| args[index] == *name)
    {
        args.insert(index + 1, OsString::from("--"));
    }
    args
}

/// The position of the first word that is neither a top-level option nor
/// the value of one.
fn subcommand_index(root: &clap::Command, args: &[OsString]) -> Option<usize> {
    let mut index = 1;
    while let Some(arg) = args.get(index) {
        let Some(word) = arg.to_str() else {
            return Some(index);
        };
        if word == "--" {
            return None;
        }
        match word.strip_prefix("--") {
            Some(long) if !long.contains('=') && takes_value(root, long) => index += 2,
            Some(_) => index += 1,
            None if word.starts_with('-') && word.len() > 1 => index += 1,
            None => return Some(index),
        }
    }
    None
}

fn takes_value(root: &clap::Command, long: &str) -> bool {
    root.get_arguments()
        .any(|arg| arg.get_long() == Some(long) && arg.get_action().takes_values())
}

/// The value of `--color` in `args`, for the cases where clap never gets to
/// tell: a command line it rejected still has to be answered in the colours
/// that were asked for.
pub fn color_option(args: &[OsString]) -> Option<&OsStr> {
    let mut words = args.iter().skip(1);
    while let Some(word) = words.next() {
        let Some(text) = word.to_str() else {
            continue;
        };
        if text == "--" {
            return None;
        }
        if text == "--color" {
            return words.next().map(OsString::as_os_str);
        }
        if let Some(value) = text.strip_prefix("--color=") {
            return Some(OsStr::new(value));
        }
    }
    None
}
