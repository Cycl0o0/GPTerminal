//! Recognising a line that is nothing but `cd`.
//!
//! Every command runs in a fresh interpreter, so a `cd` of its own changes
//! nothing that lasts. A workflow that wants the model's `cd` to carry over
//! to the next command has to apply it itself, and for that it needs to
//! know that the line is a `cd`, and where it goes when that can be told
//! without running anything.

use brush_parser::ParserOptions;
use brush_parser::ast;

use super::parse;
use super::windows;
use super::word;
use crate::decision::Dialect;

/// Where a plain `cd` line wants to go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CdTarget {
    /// `cd`, `cd ~`, `cd $HOME`.
    Home,
    /// `cd -`.
    Previous,
    /// A path: taken from the home directory when `from_home` is set,
    /// otherwise as written.
    Path { from_home: bool, path: String },
    /// Somewhere only the interpreter can tell: the operand holds a
    /// variable, another user's home, a pattern, or the line is written
    /// for PowerShell or cmd.
    Interpreter,
}

/// The target of `line` when the line is exactly one `cd`. Anything else
/// (`cd x && make`, `cd "$(git rev-parse --show-toplevel)"`, a redirection)
/// is `None`: such a line is an ordinary command.
pub(crate) fn plain_cd(line: &str, dialect: Dialect) -> Option<CdTarget> {
    match dialect {
        Dialect::Posix => posix_cd(line),
        Dialect::PowerShell | Dialect::Cmd => {
            windows::lone_cd(line, dialect).then_some(CdTarget::Interpreter)
        }
    }
}

fn posix_cd(line: &str) -> Option<CdTarget> {
    let options = ParserOptions::default();
    let program = parse(line, &options).ok()?;
    let [list] = program.complete_commands.as_slice() else {
        return None;
    };
    let [ast::CompoundListItem(and_or, ast::SeparatorOperator::Sequence)] = list.0.as_slice()
    else {
        return None;
    };
    let pipeline = &and_or.first;
    if !and_or.additional.is_empty() || pipeline.bang || pipeline.timed.is_some() {
        return None;
    }
    let [ast::Command::Simple(simple)] = pipeline.seq.as_slice() else {
        return None;
    };
    if simple.prefix.is_some() {
        return None;
    }
    let name = word::scan(&simple.word_or_name.as_ref()?.value, &options);
    if name.error.is_some() || name.arg.glob || name.arg.group || !name.arg.is("cd") {
        return None;
    }

    let mut operands: Vec<&str> = Vec::new();
    let mut options_ended = false;
    for item in simple.suffix.iter().flat_map(|suffix| &suffix.0) {
        let ast::CommandPrefixOrSuffixItem::Word(word) = item else {
            return None;
        };
        match word.value.as_str() {
            "--" if !options_ended => options_ended = true,
            "-L" | "-P" | "-e" if !options_ended => {}
            operand => operands.push(operand),
        }
    }
    let mut targets = Vec::with_capacity(operands.len());
    for operand in &operands {
        targets.push(target(operand, &options)?);
    }
    match targets.as_slice() {
        [] => Some(CdTarget::Home),
        [_] => targets.pop(),
        // zsh takes two operands for a substitution in the current path.
        _ => Some(CdTarget::Interpreter),
    }
}

/// Where one operand leads. `None` when expanding it would run a command
/// or assign a variable: the line then does more than change directory.
fn target(raw: &str, options: &ParserOptions) -> Option<CdTarget> {
    let scan = word::scan(raw, options);
    let arg = &scan.arg;
    if scan.error.is_some() || arg.substitution || scan.assigns || scan.evaluates {
        return None;
    }
    let one_word = word::brace_expand(raw, options).is_some_and(|words| words.len() == 1);
    if !one_word || arg.glob || arg.group {
        return Some(CdTarget::Interpreter);
    }
    let shown = arg.shown.as_str();
    // The home directory is the one expansion resolved here, and only when
    // the shell would expand it: a quoted `~` or `$HOME` names a directory
    // called that.
    let from_home = if arg.fixed {
        shown.strip_prefix('~').filter(|_| scan.tilde)
    } else if starts_with_home(raw) && scan.parameters == ["HOME"] {
        shown.strip_prefix("$HOME")
    } else {
        return Some(CdTarget::Interpreter);
    };
    match from_home {
        Some(rest) if rest.trim_matches('/').is_empty() => Some(CdTarget::Home),
        Some(rest) if rest.starts_with('/') => Some(CdTarget::Path {
            from_home: true,
            path: rest.trim_start_matches('/').to_owned(),
        }),
        // `~user`, `~+`, `$HOME` with text right behind it.
        Some(_) => Some(CdTarget::Interpreter),
        None if !arg.fixed || shown.is_empty() => Some(CdTarget::Interpreter),
        None if shown == "-" => Some(CdTarget::Previous),
        None => Some(CdTarget::Path {
            from_home: false,
            path: shown.to_owned(),
        }),
    }
}

/// Whether a word begins with `$HOME` or `${HOME}` and nothing more of an
/// expansion: `${HOME%/*}` is another directory.
fn starts_with_home(raw: &str) -> bool {
    let unquoted = raw.replace('"', "");
    ["$HOME", "${HOME}"].into_iter().any(|home| {
        unquoted
            .strip_prefix(home)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(from_home: bool, path: &str) -> Option<CdTarget> {
        Some(CdTarget::Path {
            from_home,
            path: path.to_owned(),
        })
    }

    fn posix(line: &str) -> Option<CdTarget> {
        plain_cd(line, Dialect::Posix)
    }

    #[test]
    fn a_plain_cd_names_its_target() {
        for (line, expected) in [
            ("cd", Some(CdTarget::Home)),
            ("  cd  ", Some(CdTarget::Home)),
            ("cd ~", Some(CdTarget::Home)),
            ("cd ~/", Some(CdTarget::Home)),
            ("cd $HOME", Some(CdTarget::Home)),
            ("cd \"$HOME\"", Some(CdTarget::Home)),
            ("cd ${HOME}/", Some(CdTarget::Home)),
            ("cd -", Some(CdTarget::Previous)),
            ("cd src", path(false, "src")),
            ("cd ./src/../lib", path(false, "./src/../lib")),
            ("cd /tmp", path(false, "/tmp")),
            ("cd 'my dir'", path(false, "my dir")),
            ("cd \"my dir\"/sub", path(false, "my dir/sub")),
            ("cd my\\ dir", path(false, "my dir")),
            ("cd ~/projects/app", path(true, "projects/app")),
            ("cd $HOME/projects", path(true, "projects")),
            ("cd \"$HOME/my projects\"", path(true, "my projects")),
            ("cd -- -weird", path(false, "-weird")),
            ("cd -P src", path(false, "src")),
            ("cd src # go there", path(false, "src")),
            ("'cd' src", path(false, "src")),
        ] {
            assert_eq!(posix(line), expected, "{line}");
        }
    }

    #[test]
    fn a_quoted_tilde_or_home_names_a_directory_called_that() {
        for (line, name) in [
            ("cd '~'", "~"),
            ("cd \"~\"", "~"),
            ("cd \\~", "~"),
            ("cd '~/x'", "~/x"),
            ("cd '$HOME'", "$HOME"),
            ("cd \\$HOME", "$HOME"),
            ("cd '$HOME/x'", "$HOME/x"),
            ("cd a~", "a~"),
        ] {
            assert_eq!(posix(line), path(false, name), "{line}");
        }
    }

    #[test]
    fn a_cd_the_shell_has_to_expand_is_left_to_the_interpreter() {
        for line in [
            "cd $PROJECT",
            "cd \"$TMPDIR\"",
            "cd $OLDPWD",
            "cd \"$PWD/..\"",
            "cd $HOMEWORK",
            "cd ${HOME}work",
            "cd ~other",
            "cd ~root/log",
            "cd ~+",
            "cd *",
            "cd src*",
            "cd {a,b}",
            "cd a b",
            "cd \"\"",
            "cd ${X:-src}",
            "cd ${HOME%/*}",
            "cd \"${PWD%/*}\"",
        ] {
            assert_eq!(posix(line), Some(CdTarget::Interpreter), "{line}");
        }
    }

    #[test]
    fn anything_more_than_a_cd_is_an_ordinary_command() {
        for line in [
            "",
            "ls",
            "cd src && make",
            "cd src; ls",
            "cd src | cat",
            "cd src &",
            "cd src > log",
            "cd \"$(git rev-parse --show-toplevel)\"",
            "cd `pwd`",
            "cd ${HOME:=/tmp}",
            "cd $((n++))",
            "cd ${a[i]}",
            "cd ${!name}",
            "cd <(ls)",
            "X=1 cd src",
            "! cd src",
            "time cd src",
            "(cd src)",
            "{ cd src; }",
            "cdx src",
            "$CMD src",
            "c* src",
            "cd 'unterminated",
            "pushd src",
        ] {
            assert_eq!(posix(line), None, "{line}");
        }
    }

    #[test]
    fn powershell_and_cmd_lines_are_never_resolved_here() {
        for (line, dialect) in [
            ("cd C:\\Users\\me", Dialect::Cmd),
            ("cd /d D:\\work", Dialect::Cmd),
            ("cd sub\\dir", Dialect::Cmd),
            ("cd \"C:\\Program Files\"", Dialect::Cmd),
            ("cd %TEMP%", Dialect::Cmd),
            ("chdir ..", Dialect::Cmd),
            ("@cd src", Dialect::Cmd),
            ("cd", Dialect::Cmd),
            ("cd C:\\Users\\me", Dialect::PowerShell),
            ("cd sub\\dir", Dialect::PowerShell),
            (
                "Set-Location -Path 'C:\\Program Files'",
                Dialect::PowerShell,
            ),
            ("sl $env:TEMP", Dialect::PowerShell),
            ("cd ~", Dialect::PowerShell),
        ] {
            assert_eq!(
                plain_cd(line, dialect),
                Some(CdTarget::Interpreter),
                "{line}"
            );
        }
        for (line, dialect) in [
            ("cd src & dir", Dialect::Cmd),
            ("cd src && dir", Dialect::Cmd),
            ("cd src > log", Dialect::Cmd),
            ("(cd src)", Dialect::Cmd),
            ("cd \"src", Dialect::Cmd),
            ("cd ^", Dialect::Cmd),
            ("sl src", Dialect::Cmd),
            ("dir", Dialect::Cmd),
            ("", Dialect::Cmd),
            ("cd src; ls", Dialect::PowerShell),
            ("cd (Get-Location)", Dialect::PowerShell),
            ("cd $(pwd)", Dialect::PowerShell),
            ("cd src | Out-Null", Dialect::PowerShell),
            ("cd 'src", Dialect::PowerShell),
            ("cd `\nsrc", Dialect::PowerShell),
            ("Get-ChildItem", Dialect::PowerShell),
        ] {
            assert_eq!(plain_cd(line, dialect), None, "{line}");
        }
    }
}
