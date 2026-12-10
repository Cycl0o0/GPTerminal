//! The last command the user ran, read from their shell's history file.
//!
//! This is the fallback of `fix`: the snippets `gpterminal init` prints hand
//! over the failed command themselves, and only a startup file that still
//! holds a 3.x snippet (`alias fuck='gpterminal fix'`) gets here. Each shell
//! writes history in its own record format; 3.x read all of them as plain
//! lines, and so returned bash's `#1700000002` timestamps, the last physical
//! line of a multi-line command, and fish commands with their escapes intact.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::env::Env;
use crate::error::Explain;
use crate::integration::is_own_command;
use crate::paths::Paths;
use crate::system::{UNKNOWN_SHELL, user_shell};

/// How much of the end of a history file is read. Histories grow without
/// bound; the last command is never further back than this.
const TAIL_BYTES: u64 = 256 * 1024;

/// A shell whose history file can be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryShell {
    Bash,
    Zsh,
    Fish,
    PowerShell,
}

impl HistoryShell {
    /// The shell a detected name (`zsh`, `pwsh`, …) stands for.
    pub fn from_name(name: &str) -> Option<HistoryShell> {
        match name {
            "bash" => Some(HistoryShell::Bash),
            "zsh" => Some(HistoryShell::Zsh),
            "fish" => Some(HistoryShell::Fish),
            "pwsh" | "powershell" => Some(HistoryShell::PowerShell),
            _ => None,
        }
    }

    /// The name `gpterminal init` takes for this shell.
    pub fn name(self) -> &'static str {
        match self {
            HistoryShell::Bash => "bash",
            HistoryShell::Zsh => "zsh",
            HistoryShell::Fish => "fish",
            HistoryShell::PowerShell => "powershell",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastCommand {
    /// The whole command, with its line breaks when it spanned lines.
    pub command: String,
    pub shell: HistoryShell,
    pub file: PathBuf,
}

#[derive(Debug, thiserror::Error)]
pub enum HistoryError {
    #[error("cannot tell which shell ran the last command")]
    UnknownShell,
    #[error("{shell} keeps no history file GPTerminal can read")]
    UnsupportedShell { shell: String },
    #[error("cannot locate the {} history file: {reason}", shell.name())]
    NoLocation {
        shell: HistoryShell,
        reason: &'static str,
    },
    #[error("{} has no history file at {}", shell.name(), path.display())]
    Missing { shell: HistoryShell, path: PathBuf },
    #[error("cannot read {}: {source}", path.display())]
    Read { path: PathBuf, source: io::Error },
    #[error("no commands found in {} history", shell.name())]
    Empty { shell: HistoryShell },
}

impl Explain for HistoryError {
    fn hint(&self) -> Option<String> {
        match self {
            HistoryError::UnknownShell | HistoryError::UnsupportedShell { .. } => {
                Some("history can be read for bash, zsh, fish and PowerShell".to_string())
            }
            HistoryError::Missing { shell, .. } | HistoryError::Empty { shell } => Some(format!(
                "add the output of `gpterminal init {}` to the shell's startup file; it hands the failed command to fix directly",
                shell.name()
            )),
            HistoryError::NoLocation { .. } | HistoryError::Read { .. } => None,
        }
    }
}

/// The most recent command in the history of the shell that started this
/// process, skipping GPTerminal's own invocations.
pub fn last_command(paths: &Paths, env: &dyn Env) -> Result<LastCommand, HistoryError> {
    last_command_of(&user_shell(env), paths, env)
}

/// [`last_command`] for a shell the caller already knows by name.
pub fn last_command_of(
    shell: &str,
    paths: &Paths,
    env: &dyn Env,
) -> Result<LastCommand, HistoryError> {
    if shell == UNKNOWN_SHELL {
        return Err(HistoryError::UnknownShell);
    }
    let shell = HistoryShell::from_name(shell).ok_or_else(|| HistoryError::UnsupportedShell {
        shell: shell.to_string(),
    })?;
    let file = history_file(shell, paths.home_dir(), env, cfg!(windows))?;
    let bytes = match read_tail(&file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(HistoryError::Missing { shell, path: file });
        }
        Err(source) => return Err(HistoryError::Read { path: file, source }),
    };
    let command = entries(shell, &bytes, env)
        .into_iter()
        .rev()
        .find(|entry| !entry.trim().is_empty() && !is_own_command(entry))
        .ok_or(HistoryError::Empty { shell })?;
    Ok(LastCommand {
        command,
        shell,
        file,
    })
}

/// Where the shell itself would look: its own variables first (`HISTFILE`,
/// `ZDOTDIR`, `XDG_DATA_HOME`, fish's session name), then its default.
fn history_file(
    shell: HistoryShell,
    home: Option<&Path>,
    env: &dyn Env,
    windows: bool,
) -> Result<PathBuf, HistoryError> {
    let home = || {
        home.map(Path::to_path_buf).ok_or(HistoryError::NoLocation {
            shell,
            reason: "the home directory is unknown",
        })
    };
    let data_dir = || -> Result<PathBuf, HistoryError> {
        match env.get("XDG_DATA_HOME") {
            Some(dir) => Ok(PathBuf::from(dir)),
            None => Ok(home()?.join(".local").join("share")),
        }
    };
    if matches!(shell, HistoryShell::Bash | HistoryShell::Zsh)
        && let Some(file) = env.get("HISTFILE")
    {
        return Ok(PathBuf::from(file));
    }
    match shell {
        HistoryShell::Bash => Ok(home()?.join(".bash_history")),
        HistoryShell::Zsh => match env.get("ZDOTDIR") {
            Some(dir) => Ok(PathBuf::from(dir).join(".zsh_history")),
            None => Ok(home()?.join(".zsh_history")),
        },
        HistoryShell::Fish => {
            let session = env
                .get("fish_history")
                .unwrap_or_else(|| "fish".to_string());
            Ok(data_dir()?.join("fish").join(format!("{session}_history")))
        }
        HistoryShell::PowerShell if windows => {
            let app_data = env.get("APPDATA").ok_or(HistoryError::NoLocation {
                shell,
                reason: "APPDATA is not set",
            })?;
            Ok(PathBuf::from(app_data)
                .join("Microsoft")
                .join("Windows")
                .join("PowerShell")
                .join("PSReadLine")
                .join("ConsoleHost_history.txt"))
        }
        HistoryShell::PowerShell => Ok(data_dir()?
            .join("powershell")
            .join("PSReadLine")
            .join("ConsoleHost_history.txt")),
    }
}

/// The last [`TAIL_BYTES`] of a file, starting at a line boundary.
fn read_tail(path: &Path) -> io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    let start = length.saturating_sub(TAIL_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    if start > 0 {
        // The read began inside a line (and, in fish's format, possibly
        // inside a record): drop what is left of it.
        let line_end = bytes.iter().position(|&byte| byte == b'\n');
        bytes.drain(..line_end.map_or(bytes.len(), |index| index + 1));
    }
    Ok(bytes)
}

/// The commands in a history file, oldest first.
fn entries(shell: HistoryShell, bytes: &[u8], env: &dyn Env) -> Vec<String> {
    match shell {
        // bash stamps commands whenever the variable is set, even to nothing.
        HistoryShell::Bash => bash_entries(
            &String::from_utf8_lossy(bytes),
            env.var("HISTTIMEFORMAT").is_some(),
        ),
        HistoryShell::Zsh => zsh_entries(&String::from_utf8_lossy(&unmetafy(bytes))),
        HistoryShell::Fish => fish_entries(&String::from_utf8_lossy(bytes)),
        HistoryShell::PowerShell => powershell_entries(&String::from_utf8_lossy(bytes)),
    }
}

/// With `HISTTIMEFORMAT` set, bash writes `#<epoch>` before each command,
/// and the lines between two such stamps are one command (several lines
/// with `lithist`). Lines no stamp precedes are commands of their own.
///
/// The lines after the last stamp can be either: one command of several
/// lines, or the stamped command followed by everything typed since
/// `HISTTIMEFORMAT` was taken out of the startup file, which bash appends
/// bare. Read as one command, the second case hands `fix` every command of
/// the last weeks joined together. They are therefore joined only when
/// `stamps_every_command` says the variable is still set, which is when
/// bash would have stamped a later command. Otherwise each line counts as
/// a command, as it does for bash itself when it reads the file back; the
/// price is that a last command of several lines yields its final line
/// when the variable is set but not exported.
fn bash_entries(text: &str, stamps_every_command: bool) -> Vec<String> {
    let is_stamp = |line: &str| {
        line.len() > 1 && line.starts_with('#') && line[1..].bytes().all(|b| b.is_ascii_digit())
    };
    let mut entries: Vec<String> = Vec::new();
    // The lines since the last stamp; `None` before the first one.
    let mut stamped: Option<Vec<&str>> = None;
    for line in text.lines() {
        if is_stamp(line) {
            if let Some(lines) = stamped.replace(Vec::new())
                && !lines.is_empty()
            {
                entries.push(lines.join("\n"));
            }
        } else if let Some(lines) = &mut stamped {
            lines.push(line);
        } else {
            entries.push(line.to_string());
        }
    }
    match stamped {
        Some(lines) if stamps_every_command && !lines.is_empty() => entries.push(lines.join("\n")),
        Some(lines) => entries.extend(lines.into_iter().map(str::to_string)),
        None => {}
    }
    entries
}

/// zsh ends every line of a multi-line command but the last with a
/// backslash, and with `EXTENDED_HISTORY` starts each command with
/// `: <start>:<elapsed>;`.
fn zsh_entries(text: &str) -> Vec<String> {
    continued_entries(text, '\\')
        .into_iter()
        .map(|entry| match extended_prefix_len(&entry) {
            Some(length) => entry[length..].to_string(),
            None => entry,
        })
        .collect()
}

/// The length of a leading `: 1700000000:0;`. A command that merely starts
/// with `: ` (the null command with arguments) has no such prefix; 3.x cut
/// it at its first semicolon.
fn extended_prefix_len(entry: &str) -> Option<usize> {
    let rest = entry.strip_prefix(": ")?;
    let (start, rest) = rest.split_once(':')?;
    let (elapsed, _) = rest.split_once(';')?;
    let numeric = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    (numeric(start.trim_start()) && numeric(elapsed))
        .then(|| ": ".len() + start.len() + 1 + elapsed.len() + 1)
}

/// zsh stores the bytes it uses as internal tokens (0x83 to 0xa2) as the
/// marker 0x83 followed by the byte with bit 5 flipped. Multi-byte UTF-8
/// characters contain such bytes, so non-ASCII commands are garbled until
/// this is undone.
fn unmetafy(bytes: &[u8]) -> Vec<u8> {
    const META: u8 = 0x83;
    let mut plain = Vec::with_capacity(bytes.len());
    let mut iter = bytes.iter().copied();
    while let Some(byte) = iter.next() {
        match (byte, iter.clone().next()) {
            (META, Some(next)) => {
                plain.push(next ^ 0x20);
                iter.next();
            }
            _ => plain.push(byte),
        }
    }
    plain
}

/// fish keeps a YAML-like list: `- cmd: <command>` followed by indented
/// `when:` and `paths:` lines. Inside the command a line break is written
/// `\n` and a backslash `\\`.
fn fish_entries(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| line.strip_prefix("- cmd: "))
        .map(|escaped| {
            let mut command = String::with_capacity(escaped.len());
            let mut chars = escaped.chars();
            while let Some(c) = chars.next() {
                match (c, chars.clone().next()) {
                    ('\\', Some('n')) => {
                        command.push('\n');
                        chars.next();
                    }
                    ('\\', Some('\\')) => {
                        command.push('\\');
                        chars.next();
                    }
                    _ => command.push(c),
                }
            }
            command
        })
        .collect()
}

/// PSReadLine ends every line of a multi-line command but the last with a
/// backtick.
fn powershell_entries(text: &str) -> Vec<String> {
    continued_entries(text, '`')
}

/// Lines joined into entries: a line ending in `continuation` goes on in
/// the next one.
fn continued_entries(text: &str, continuation: char) -> Vec<String> {
    let mut entries = Vec::new();
    let mut pending: Option<String> = None;
    for line in text.lines() {
        let mut entry = match pending.take() {
            Some(mut started) => {
                started.push('\n');
                started
            }
            None => String::new(),
        };
        match line.strip_suffix(continuation) {
            Some(head) => {
                entry.push_str(head);
                pending = Some(entry);
            }
            None => {
                entry.push_str(line);
                entries.push(entry);
            }
        }
    }
    entries.extend(pending);
    entries
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::MapEnv;

    struct Home {
        dir: tempfile::TempDir,
    }

    impl Home {
        fn new() -> Home {
            Home {
                dir: tempfile::tempdir().unwrap(),
            }
        }

        fn paths(&self) -> Paths {
            Paths::at(self.dir.path().join("state")).with_home(self.dir.path())
        }

        fn write(&self, relative: &str, contents: impl AsRef<[u8]>) -> PathBuf {
            let path = self.dir.path().join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, contents).unwrap();
            path
        }

        fn last(&self, shell: &str) -> Result<LastCommand, HistoryError> {
            last_command_of(shell, &self.paths(), &MapEnv::new())
        }
    }

    #[test]
    fn bash_returns_the_last_line_that_is_not_ours() {
        let home = Home::new();
        let file = home.write(
            ".bash_history",
            "ls -la\ngit psuh origin main\ngpterminal fix\nfuck\n\n",
        );
        let last = home.last("bash").unwrap();
        assert_eq!(last.command, "git psuh origin main");
        assert_eq!(last.shell, HistoryShell::Bash);
        assert_eq!(last.file, file);
    }

    #[test]
    fn bash_timestamps_are_never_returned_as_the_command() {
        let home = Home::new();
        // 3.x answered `#1700000002` here.
        home.write(
            ".bash_history",
            "#1700000001\nmake tset\n#1700000002\nfuck\n#1700000003\ngpterminal fix\n",
        );
        assert_eq!(home.last("bash").unwrap().command, "make tset");
    }

    #[test]
    fn bash_multi_line_entries_under_timestamps_come_back_whole() {
        let text = "old line\n#1700000001\nfor f in *; do\n  echo $f\ndone\n#1700000002\nls\n";
        let whole = ["old line", "for f in *; do\n  echo $f\ndone", "ls"];
        assert_eq!(bash_entries(text, false), whole);
        assert_eq!(bash_entries(text, true), whole);
        // Without timestamps every line stands alone, comments included.
        assert_eq!(bash_entries("a\n#note\nb\n", false), ["a", "#note", "b"]);

        // The last command spans lines: bash still stamps every command, so
        // what follows the last stamp is that one command.
        let home = Home::new();
        home.write(
            ".bash_history",
            "#1700000001\nls\n#1700000002\nfor f in *; do\n  echo $f\ndone\n",
        );
        let stamping = MapEnv::new().with("HISTTIMEFORMAT", "%F %T ");
        assert_eq!(
            last_command_of("bash", &home.paths(), &stamping)
                .unwrap()
                .command,
            "for f in *; do\n  echo $f\ndone"
        );
    }

    #[test]
    fn bash_commands_typed_after_timestamps_were_turned_off_stay_separate() {
        // `HISTTIMEFORMAT` was set for a while and then removed: bash
        // appends bare lines behind the last stamped command. As one entry
        // they would be the command "make test\nls -la\ncd src\ngit psuh ...".
        let home = Home::new();
        home.write(
            ".bash_history",
            "#1700000001\nmake test\nls -la\ncd src\ngit psuh origin main\n",
        );
        assert_eq!(home.last("bash").unwrap().command, "git psuh origin main");
        assert_eq!(
            bash_entries("#1700000001\nmake test\nls -la\ncd src\n", false),
            ["make test", "ls -la", "cd src"]
        );

        // A comment someone typed looks like a stamp, and must not glue the
        // commands after it together either.
        home.write(".bash_history", "echo one\n#42\necho two\necho three\n");
        assert_eq!(home.last("bash").unwrap().command, "echo three");
        assert_eq!(
            bash_entries("echo one\n#42\necho two\necho three\n", false),
            ["echo one", "echo two", "echo three"]
        );
    }

    #[test]
    fn zsh_extended_history_is_stripped_and_continuations_joined() {
        let home = Home::new();
        home.write(
            ".zsh_history",
            ": 1700000000:0;echo one\n: 1700000001:2;for f in *; do\\\n  echo $f\\\ndone\n: 1700000002:0;gptdo fix it\n",
        );
        // 3.x answered `done`.
        assert_eq!(
            home.last("zsh").unwrap().command,
            "for f in *; do\n  echo $f\ndone"
        );
    }

    #[test]
    fn zsh_plain_lines_starting_with_a_colon_keep_their_text() {
        // 3.x cut this at the first semicolon.
        assert_eq!(
            zsh_entries(": ${FOO:=bar}; echo $FOO\nls\n"),
            [": ${FOO:=bar}; echo $FOO", "ls"]
        );
        assert_eq!(zsh_entries(": 1700000000:15;sleep 15\n"), ["sleep 15"]);
        assert_eq!(zsh_entries(":  1700000000:0;padded\n"), ["padded"]);
    }

    #[test]
    fn zsh_metafied_bytes_are_decoded() {
        let home = Home::new();
        // "echo Ä": Ä is C3 84, and zsh writes 84 as 83 A4.
        let mut bytes = b": 1700000000:0;echo \xc3".to_vec();
        bytes.extend_from_slice(&[0x83, 0x84 ^ 0x20]);
        bytes.push(b'\n');
        home.write(".zsh_history", bytes);
        // 3.x answered with the two raw bytes, which are not valid UTF-8.
        assert_eq!(home.last("zsh").unwrap().command, "echo Ä");
    }

    #[test]
    fn fish_commands_are_unescaped_and_other_fields_ignored() {
        let home = Home::new();
        home.write(
            ".local/share/fish/fish_history",
            "- cmd: echo one\n  when: 1700000000\n- cmd: printf \"a\\\\nb\"\\nls\n  when: 1700000001\n  paths:\n    - cmd: not-a-command\n- cmd: fuck\n  when: 1700000002\n",
        );
        assert_eq!(home.last("fish").unwrap().command, "printf \"a\\nb\"\nls");
    }

    #[test]
    fn powershell_backtick_continuations_are_joined() {
        assert_eq!(
            powershell_entries("Get-ChildItem `\n  -Recurse `\n  -Filter *.rs\r\ngit status\r\n"),
            ["Get-ChildItem \n  -Recurse \n  -Filter *.rs", "git status"]
        );
        let home = Home::new();
        home.write(
            ".local/share/powershell/PSReadLine/ConsoleHost_history.txt",
            "git comit -m x\ngpterminal.exe fix\n",
        );
        if !cfg!(windows) {
            let last = home.last("pwsh").unwrap();
            assert_eq!(last.command, "git comit -m x");
            assert_eq!(last.shell, HistoryShell::PowerShell);
        }
    }

    #[test]
    fn only_whole_first_words_count_as_our_own_commands() {
        let home = Home::new();
        // 3.x matched by prefix: it skipped `gptdocs build` and kept `vibe`.
        home.write(
            ".bash_history",
            "ls\ngptdocs build\nvibe list files\nrisk rm x\n",
        );
        assert_eq!(home.last("bash").unwrap().command, "gptdocs build");
    }

    #[test]
    fn the_shell_s_own_variables_decide_where_the_file_is() {
        let home = Path::new("/home/ada");
        let file = |shell, env: &MapEnv, windows| {
            history_file(shell, Some(home), env, windows)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/")
        };
        let none = MapEnv::new();
        assert_eq!(
            file(HistoryShell::Bash, &none, false),
            "/home/ada/.bash_history"
        );
        assert_eq!(
            file(HistoryShell::Zsh, &none, false),
            "/home/ada/.zsh_history"
        );
        assert_eq!(
            file(HistoryShell::Fish, &none, false),
            "/home/ada/.local/share/fish/fish_history"
        );
        assert_eq!(
            file(HistoryShell::PowerShell, &none, false),
            "/home/ada/.local/share/powershell/PSReadLine/ConsoleHost_history.txt"
        );

        let custom = MapEnv::new()
            .with("HISTFILE", "/var/hist/mine")
            .with("ZDOTDIR", "/home/ada/.config/zsh")
            .with("XDG_DATA_HOME", "/data")
            .with("fish_history", "work")
            .with("APPDATA", "C:/Users/Ada/AppData/Roaming");
        assert_eq!(file(HistoryShell::Bash, &custom, false), "/var/hist/mine");
        assert_eq!(file(HistoryShell::Zsh, &custom, false), "/var/hist/mine");
        assert_eq!(
            file(HistoryShell::Fish, &custom, false),
            "/data/fish/work_history"
        );
        assert_eq!(
            file(HistoryShell::PowerShell, &custom, true),
            "C:/Users/Ada/AppData/Roaming/Microsoft/Windows/PowerShell/PSReadLine/ConsoleHost_history.txt"
        );

        let zdotdir = MapEnv::new().with("ZDOTDIR", "/home/ada/.config/zsh");
        assert_eq!(
            file(HistoryShell::Zsh, &zdotdir, false),
            "/home/ada/.config/zsh/.zsh_history"
        );
    }

    #[test]
    fn a_location_that_cannot_be_worked_out_is_an_error_not_a_guess() {
        let none = MapEnv::new();
        let no_home = history_file(HistoryShell::Bash, None, &none, false).unwrap_err();
        assert_eq!(
            no_home.to_string(),
            "cannot locate the bash history file: the home directory is unknown"
        );
        let no_app_data = history_file(
            HistoryShell::PowerShell,
            Some(Path::new("C:/Users/Ada")),
            &none,
            true,
        )
        .unwrap_err();
        assert_eq!(
            no_app_data.to_string(),
            "cannot locate the powershell history file: APPDATA is not set"
        );
        // HISTFILE needs no home.
        let env = MapEnv::new().with("HISTFILE", "/var/hist/mine");
        assert!(history_file(HistoryShell::Zsh, None, &env, false).is_ok());
    }

    #[test]
    fn shells_without_a_readable_history_are_named() {
        let home = Home::new();
        home.write(".bash_history", "ls\n");
        // 3.x read ~/.bash_history for every shell it did not know.
        for shell in ["cmd", "nu", "sh", "gptsh"] {
            let error = home.last(shell).unwrap_err();
            assert!(matches!(error, HistoryError::UnsupportedShell { .. }));
            assert_eq!(
                error.to_string(),
                format!("{shell} keeps no history file GPTerminal can read")
            );
            assert!(
                error
                    .hint()
                    .unwrap()
                    .contains("bash, zsh, fish and PowerShell")
            );
        }
        assert!(matches!(
            home.last(UNKNOWN_SHELL),
            Err(HistoryError::UnknownShell)
        ));
    }

    #[test]
    fn a_missing_or_exhausted_history_points_at_the_init_snippet() {
        let home = Home::new();
        let missing = home.last("zsh").unwrap_err();
        assert!(matches!(missing, HistoryError::Missing { .. }));
        assert!(
            missing
                .to_string()
                .starts_with("zsh has no history file at ")
        );
        assert!(missing.hint().unwrap().contains("`gpterminal init zsh`"));

        home.write(
            ".zsh_history",
            ": 1700000000:0;fuck\n: 1700000001:0;gpterminal fix\n\n",
        );
        let empty = home.last("zsh").unwrap_err();
        assert_eq!(empty.to_string(), "no commands found in zsh history");
        assert!(empty.hint().unwrap().contains("`gpterminal init zsh`"));
    }

    #[test]
    fn only_the_end_of_a_large_history_is_read() {
        let home = Home::new();
        let mut text = String::new();
        while (text.len() as u64) < TAIL_BYTES * 2 {
            text.push_str("echo an old command that fills the file\n");
        }
        text.push_str("cargo biuld\n");
        let file = home.write(".bash_history", &text);

        let tail = read_tail(&file).unwrap();
        assert!(tail.len() as u64 <= TAIL_BYTES);
        assert!(tail.starts_with(b"echo an old command"));
        assert_eq!(home.last("bash").unwrap().command, "cargo biuld");
    }
}
