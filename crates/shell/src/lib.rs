//! `gptsh`: GPTerminal as a shell.
//!
//! A bash-compatible interpreter with its own line editor, able to be a
//! login shell. The same executable is the shell when it is run as
//! `gpterminal shell` or under the name `gptsh`; [`invoked_as_shell`] tells
//! the second case from `argv[0]`, before any other argument is read.
//!
//! The shell that reads no terminal (`-c`, a script, commands on standard
//! input) loads no settings and prints nothing of its own: other programs
//! run `$SHELL -c` and must get exactly a shell.
//!
//! The rest of the program extends an interactive session through
//! [`Extensions`], built by the function given to [`run`]: a [`LineHook`]
//! that sees each typed line before it runs, [`HostBuiltin`]s, and key
//! bindings.

use std::ffi::{OsStr, OsString};
use std::path::Path;

use gpterminal_core::settings::ThemeMode;
use gpterminal_core::{Explain as _, ProcessEnv};
use gpterminal_ui::{ColorChoice, Term};

pub mod assist;
mod builtins;
mod engine;
pub mod install;
mod interactive;
mod startup;

pub use engine::{BuiltinCall, Flags, HostBuiltin, NAME};
pub use interactive::{Extensions, LineAction, LineHook, Ran, Session, Typed};
pub use startup::{Invocation, Options, PREVIOUS_SHELL_KEY, Source, UsageError};

/// Whether the program was started as the shell: under the name `gptsh`, or
/// with a leading `-` in `argv[0]`, which is how `login` and terminal
/// emulators start a login shell.
pub fn invoked_as_shell(argv0: &OsStr) -> bool {
    let text = argv0.to_string_lossy();
    if text.starts_with('-') {
        return true;
    }
    Path::new(argv0)
        .file_stem()
        .is_some_and(|stem| stem.eq_ignore_ascii_case(NAME))
}

/// Runs the shell and returns its exit status.
///
/// `extend` is called once, and only for a session on a terminal, after the
/// shell is built and before its startup files run.
///
/// The shell runs on a thread of its own, with its own async runtime, and
/// this call blocks until it has ended. It may be made from inside another
/// runtime, whose thread it then holds for as long as the shell lives.
pub fn run(options: Options, extend: impl FnOnce(&Session) -> Extensions + Send) -> u8 {
    startup::launch(options, extend)
}

/// Runs the shell from a whole command line, `argv[0]` included, reading it
/// the way bash reads its own. A leading `-` in `argv[0]` makes a login
/// shell.
pub fn run_as_gptsh(
    argv: impl IntoIterator<Item = OsString>,
    extend: impl FnOnce(&Session) -> Extensions + Send,
) -> u8 {
    let mut argv = argv.into_iter();
    let argv0 = argv.next().unwrap_or_else(|| OsString::from(NAME));
    let argv0 = argv0.to_string_lossy().into_owned();
    match Options::parse(argv) {
        Ok(Invocation::Shell(mut options)) => {
            options.login |= argv0.starts_with('-');
            options.name = Some(argv0);
            run(options, extend)
        }
        Ok(Invocation::Help) => {
            let term = plain_term();
            let out = term.out();
            let _ = out.line(format!("usage: {}", startup::USAGE));
            let _ = out.line(
                "Without a command or a script, commands are read from standard input; on a terminal that is the interactive shell.",
            );
            0
        }
        Ok(Invocation::Version) => {
            let _ = plain_term()
                .out()
                .line(format!("{NAME} {}", env!("CARGO_PKG_VERSION")));
            0
        }
        Err(error) => {
            let term = plain_term();
            let err = term.err();
            let _ = err.line(format!("{NAME}: {error}"));
            if let Some(hint) = error.hint() {
                let _ = err.line(hint);
            }
            error.exit_code()
        }
    }
}

fn plain_term() -> Term {
    Term::detect(&ProcessEnv, ColorChoice::Auto, ThemeMode::Auto)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shell_is_known_by_its_name_or_a_leading_dash() {
        for argv0 in [
            "gptsh",
            "/usr/local/bin/gptsh",
            "-gptsh",
            "-gpterminal",
            "-",
            "gptsh.exe",
            "GPTSH.EXE",
        ] {
            assert!(invoked_as_shell(OsStr::new(argv0)), "{argv0}");
        }
        for argv0 in [
            "gpterminal",
            "/usr/local/bin/gpterminal",
            "gptshell",
            "./target/debug/gpterminal",
            "",
        ] {
            assert!(!invoked_as_shell(OsStr::new(argv0)), "{argv0}");
        }
    }
}
