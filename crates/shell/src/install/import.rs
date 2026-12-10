//! The starter `profile` and `rc` an install writes, so that a session in
//! the new login shell finds the programs and shortcuts the old one had.
//!
//! The old shell is asked what it exports when it starts, in a bare
//! environment: what comes back beyond that environment is what its startup
//! files set, and what `gptsh` therefore has to set itself. Variables that
//! belong to one session are left out. So are variables whose names or
//! values look like credentials: a secret is not copied into another file
//! behind its owner's back; the names are listed for the user instead.
//!
//! A shell that cannot be asked gets nothing copied from it. The
//! environment the install runs in is no stand-in: it holds what this one
//! session activated (a virtualenv, a conda environment, the variables of
//! the terminal it runs in), which every later login would inherit.

use std::path::{Path, PathBuf};
use std::time::Duration;

use gpterminal_core::fsutil::{self, Access};
use gpterminal_core::{Env, Redactor, integration, redact};
use gpterminal_exec::Program;

use super::{InstallError, System};
use crate::engine::{NAME, quote_word};

/// How long the old shell may take to start and answer.
const ASK_TIMEOUT: Duration = Duration::from_secs(30);

/// The search path a session has before any startup file ran.
const BARE_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

const ENVIRONMENT_BEGINS: &str = "gptsh:environment:begins";
const ENVIRONMENT_ENDS: &str = "gptsh:environment:ends";
const ALIASES_BEGIN: &str = "gptsh:aliases:begin";
const ALIASES_END: &str = "gptsh:aliases:end";

/// Variables that describe one session, one terminal or one login, by
/// name.
const OF_THE_SESSION: &[&str] = &[
    "_",
    "COLORTERM",
    "COLUMNS",
    "DBUS_SESSION_BUS_ADDRESS",
    "DISPLAY",
    "GPG_TTY",
    "HOME",
    "LINES",
    "LOGNAME",
    "LaunchInstanceID",
    "MAIL",
    "NVM_BIN",
    "NVM_INC",
    "OLDPWD",
    "PWD",
    "PYENV_SHELL",
    "SECURITYSESSIONID",
    "SHELL",
    "SHLVL",
    "STY",
    "TERM",
    "TMPDIR",
    "TTY",
    "USER",
    "VIRTUAL_ENV",
    "VIRTUAL_ENV_PROMPT",
    "WAYLAND_DISPLAY",
    "WINDOWID",
    "XAUTHORITY",
    "XDG_RUNTIME_DIR",
];

/// The same, by the start of the name.
const OF_THE_SESSION_PREFIXES: &[&str] = &[
    "ALACRITTY_",
    "Apple_PubSub",
    "BASH_FUNC_",
    "CONDA_",
    "GNOME_TERMINAL_",
    // Settings of one GPTerminal run, `GPTERMINAL_CONFIG_DIR` among them.
    "GPTERMINAL_",
    "ITERM_",
    "KITTY_",
    "KONSOLE_",
    "P9K_",
    "SSH_",
    "STARSHIP_",
    "TERM_",
    "TMUX",
    "VTE_",
    "WEZTERM_",
    "WT_",
    "XDG_SESSION_",
    "XPC_",
    "_CE_",
    "_P9K_",
    "__CF",
];

/// Parts of a name that mark its value as a secret.
const CREDENTIAL_WORDS: &[&str] = &[
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASSWD",
    "PASSPHRASE",
    "CREDENTIAL",
    "APIKEY",
    "API_KEY",
    "ACCESS_KEY",
    "PRIVATE_KEY",
];

/// What was written, and what was held back.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Starters {
    pub written: Vec<PathBuf>,
    /// The names of the variables that were not copied because they look
    /// like credentials.
    pub withheld: Vec<String>,
    /// Whether the old shell answered; when it did not, nothing was copied.
    pub asked: bool,
}

/// Which grammar the old shell's own startup files are in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Family {
    Bash,
    Zsh,
    Fish,
    /// A shell this module does not know how to ask.
    Other,
}

impl Family {
    fn of(shell: &Path) -> Family {
        match shell.file_name().and_then(|name| name.to_str()) {
            Some("bash") => Family::Bash,
            Some("zsh") => Family::Zsh,
            Some("fish") => Family::Fish,
            _ => Family::Other,
        }
    }

    /// What the shell is asked to run, as a login and interactive shell so
    /// that all of its startup files have run. The markers set the answer
    /// apart from whatever those files print.
    fn question(self) -> Option<String> {
        let environment = format!("echo {ENVIRONMENT_BEGINS}; env; echo {ENVIRONMENT_ENDS}");
        match self {
            // `-L` prints aliases as the commands that define them.
            Family::Zsh => Some(format!(
                "{environment}; echo {ALIASES_BEGIN}; alias -L; echo {ALIASES_END}"
            )),
            // The starter rc of a bash user sources `~/.bashrc`, aliases
            // included; fish keeps its shortcuts as functions.
            Family::Bash | Family::Fish => Some(environment),
            Family::Other => None,
        }
    }
}

/// What the old shell had.
#[derive(Debug, Default, PartialEq, Eq)]
struct Found {
    exports: Vec<(String, String)>,
    withheld: Vec<String>,
    aliases: Vec<(String, String)>,
    /// Whether the old shell itself answered. When it did not, there is
    /// nothing else.
    asked: bool,
}

/// Writes the starters among `wanted` (the ones that do not exist yet).
/// Dropped before it is done, it stops the old shell it was asking and
/// writes nothing.
pub(super) async fn starters(
    system: &System,
    previous: &Path,
    wanted: &[PathBuf],
) -> Result<Starters, InstallError> {
    if wanted.is_empty() {
        return Ok(Starters::default());
    }
    let found = find(system, previous).await;
    let paths = &system.paths;
    let files = [
        (paths.shell_profile_file(), profile(previous, &found)),
        (paths.shell_rc_file(), rc(previous, &found)),
    ];
    let mut written = Vec::new();
    for (file, text) in files {
        if !wanted.contains(&file) {
            continue;
        }
        fsutil::create_private_dir(&paths.shell_dir())
            .and_then(|()| fsutil::write_atomic(&file, text.as_bytes(), Access::Private))
            .map_err(|source| InstallError::Write {
                path: file.clone(),
                source,
            })?;
        written.push(file);
    }
    Ok(Starters {
        written,
        withheld: found.withheld,
        asked: found.asked,
    })
}

async fn find(system: &System, previous: &Path) -> Found {
    let bare = bare_environment(system.env.as_ref(), previous);
    let answer = match Family::of(previous).question() {
        Some(question) => ask(previous, &bare, &question).await,
        None => None,
    };
    let answer = answer.as_deref();
    let Some(environment) =
        answer.and_then(|answer| between(answer, ENVIRONMENT_BEGINS, ENVIRONMENT_ENDS))
    else {
        return Found::default();
    };
    let (exports, withheld) = exported(parse_environment(&environment), &bare);
    Found {
        exports,
        withheld,
        aliases: answer
            .and_then(|answer| between(answer, ALIASES_BEGIN, ALIASES_END))
            .map(|text| parse_aliases(&text))
            .unwrap_or_default(),
        asked: true,
    }
}

/// What a login hands a shell before its startup files run. The locale is
/// what the terminal passes on, as here: without it a system file's
/// fallback (`LANG=C.UTF-8` when none is set) would look like the user's
/// choice, and the profile would impose it on every terminal.
pub(super) fn bare_environment(env: &dyn Env, previous: &Path) -> Vec<(String, String)> {
    let mut bare: Vec<(String, String)> = ["HOME", "USER", "LOGNAME", "TERM"]
        .into_iter()
        .filter_map(|name| Some((name.to_owned(), env.get(name)?)))
        .collect();
    bare.extend(
        env.vars()
            .into_iter()
            .filter(|(name, _)| name == "LANG" || name.starts_with("LC_")),
    );
    bare.push((String::from("SHELL"), previous.display().to_string()));
    bare.push((String::from("PATH"), String::from(BARE_PATH)));
    bare
}

/// Starts the old shell in the bare environment and returns what it
/// printed, or `None` when it did not run to a good end.
async fn ask(shell: &Path, bare: &[(String, String)], question: &str) -> Option<String> {
    let output = Program::new("env")
        .arg("-i")
        .args(bare.iter().map(|(name, value)| format!("{name}={value}")))
        .arg(shell)
        .args(["-l", "-i", "-c", question])
        .timeout(ASK_TIMEOUT)
        .output()
        .await
        .ok()?;
    output.success().then(|| output.stdout_text())
}

/// The lines of `text` between a line that is `begin` and the next that is
/// `end`.
fn between(text: &str, begin: &str, end: &str) -> Option<String> {
    let mut lines = text.lines().skip_while(|line| line.trim_end() != begin);
    lines.next()?;
    let mut inside = Vec::new();
    for line in lines {
        if line.trim_end() == end {
            return Some(inside.join("\n"));
        }
        inside.push(line);
    }
    None
}

/// The name and value a line of `env` output opens with, when it opens a
/// variable. A function bash exported is one too, under a name that ends in
/// `%%`; it has to be seen as one for the lines of its body not to be taken
/// for more of the variable before it.
fn starts_a_variable(line: &str) -> Option<(&str, &str)> {
    let (name, value) = line.split_once('=')?;
    let word = name.strip_suffix("%%").unwrap_or(name);
    let mut chars = word.chars();
    let first = chars.next()?;
    ((first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_'))
    .then_some((name, value))
}

/// The variables in the output of `env`. A value that runs over several
/// lines cannot be told from the variables after it, so such a variable is
/// left out.
pub(super) fn parse_environment(output: &str) -> Vec<(String, String)> {
    let mut variables: Vec<(String, String)> = Vec::new();
    let mut last_is_whole = true;
    for line in output.lines() {
        match starts_a_variable(line) {
            Some((name, value)) => {
                if !last_is_whole {
                    variables.pop();
                }
                variables.push((name.to_owned(), value.to_owned()));
                last_is_whole = true;
            }
            None => last_is_whole = false,
        }
    }
    if !last_is_whole {
        variables.pop();
    }
    variables
}

fn of_the_session(name: &str) -> bool {
    OF_THE_SESSION.contains(&name)
        || OF_THE_SESSION_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

/// Whether a variable is one whose value should not be copied: its name
/// says secret, or the redactor that guards every request would mask it.
fn looks_like_a_credential(name: &str, value: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    CREDENTIAL_WORDS.iter().any(|word| upper.contains(word))
        || upper.ends_with("_KEY")
        || redact::contains_mask(&Redactor::new().redact(&format!("{name}={value}")))
}

/// Of `variables`, the ones to export (`PATH` first, then by name) and the
/// names of the ones held back as credentials. Whatever `bare` already has
/// with the same value was not set by a startup file.
pub(super) fn exported(
    variables: Vec<(String, String)>,
    bare: &[(String, String)],
) -> (Vec<(String, String)>, Vec<String>) {
    let mut exports = Vec::new();
    let mut withheld = Vec::new();
    for (name, value) in variables {
        if bare.contains(&(name.clone(), value.clone())) || of_the_session(&name) {
            continue;
        }
        if looks_like_a_credential(&name, &value) {
            withheld.push(name);
        } else {
            exports.push((name, value));
        }
    }
    exports.sort_by(|(a, _), (b, _)| (a != "PATH", a).cmp(&(b != "PATH", b)));
    exports.dedup_by(|(a, _), (b, _)| a == b);
    withheld.sort();
    withheld.dedup();
    (exports, withheld)
}

/// The aliases in the output of `alias` or `alias -L` that this shell can
/// take over: plain ones (zsh's global and suffix aliases have no
/// counterpart) whose value is written in quoting that needs no shell to
/// read. The shell's own aliases are not replaced.
pub(super) fn parse_aliases(output: &str) -> Vec<(String, String)> {
    output.lines().filter_map(parse_alias).collect()
}

fn parse_alias(line: &str) -> Option<(String, String)> {
    let definition = line.strip_prefix("alias ")?;
    // After `--` a name may start with a dash; before it, a dash starts an
    // option (`-g`, `-s`).
    let definition = match definition.strip_prefix("-- ") {
        Some(definition) => definition,
        None if definition.starts_with('-') => return None,
        None => definition,
    };
    let (name, value) = definition.split_once('=')?;
    let usable = !name.is_empty()
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | '+' | ':' | ','));
    if !usable || name == "quit" || integration::subcommand_for(name).is_some() {
        return None;
    }
    Some((name.to_owned(), unquoted(value)?))
}

/// The text a shell word of plain characters, single-quoted stretches and
/// backslash escapes stands for; `None` for any other quoting.
fn unquoted(word: &str) -> Option<String> {
    let mut text = String::new();
    let mut chars = word.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => loop {
                match chars.next()? {
                    '\'' => break,
                    c => text.push(c),
                }
            },
            '\\' => text.push(chars.next()?),
            '"' | '$' | '`' => return None,
            c if c.is_whitespace() => return None,
            c => text.push(c),
        }
    }
    Some(text)
}

fn single_quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn profile(previous: &Path, found: &Found) -> String {
    let source = if found.asked {
        format!("from what {} exported when it started", previous.display())
    } else {
        format!(
            "empty: {} could not be asked what it exports",
            previous.display()
        )
    };
    let mut text = format!(
        "# The environment a {NAME} login session starts with.\n\
         #\n\
         # Written once by `{binary} shell install`, {source}.\n\
         # {NAME} reads it after /etc/profile and ~/.profile when it is a login shell.\n\
         # Change it as you like: it is not written again.\n",
        binary = integration::BINARY,
    );
    if !found.exports.is_empty() {
        text.push('\n');
    }
    for (name, value) in &found.exports {
        text.push_str(&format!("export {name}={}\n", quote_word(value)));
    }
    if !found.withheld.is_empty() {
        text.push_str(
            "\n# Not copied, because the names look like credentials. Set the ones you need:\n",
        );
        for name in &found.withheld {
            text.push_str(&format!("# export {name}=\n"));
        }
    }
    text
}

fn rc(previous: &Path, found: &Found) -> String {
    let mut text = format!(
        "# Read by every interactive {NAME} session.\n\
         #\n\
         # Written once by `{binary} shell install`.\n\
         # Change it as you like: it is not written again.\n",
        binary = integration::BINARY,
    );
    if Family::of(previous) == Family::Bash {
        text.push_str(
            "\n# The settings of the shell this account had before.\n\
             [ -f ~/.bashrc ] && . ~/.bashrc\n",
        );
    }
    if !found.aliases.is_empty() {
        text.push_str(&format!("\n# The aliases {} had.\n", previous.display()));
    }
    for (name, value) in &found.aliases {
        text.push_str(&format!("alias {name}={}\n", single_quoted(value)));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    const ENV_OUTPUT: &str = "\
TERM_PROGRAM=iTerm.app
SHELL=/bin/zsh
TMPDIR=/var/folders/xy/T/
EDITOR=nvim
PATH=/opt/homebrew/bin:/Users/sam/.cargo/bin:/usr/bin:/bin
GITHUB_TOKEN=ghp_0123456789abcdefghijklmnopqrstuvwxyzAB
OPENAI_API_KEY=sk-proj-abcdefghijklmnopqrstuvwxyz0123456789
SSH_AUTH_SOCK=/private/tmp/com.apple.launchd.x/Listeners
HOME=/Users/sam
LANG=fr_FR.UTF-8
LESS=-R
GREETING=hello
world
PAGER=less
BASH_FUNC_nvm%%=() {  echo nvm
}
GOPATH=/Users/sam/go
EMPTY=
SIGNING_KEY=abc
_=/usr/bin/env";

    #[test]
    fn the_output_of_env_is_read_one_variable_per_line() {
        let variables = parse_environment(ENV_OUTPUT);
        let names: Vec<&str> = variables.iter().map(|(name, _)| name.as_str()).collect();
        // `GREETING` runs over two lines and the exported function over
        // three: neither can be read back, and what follows them can.
        assert_eq!(
            names,
            [
                "TERM_PROGRAM",
                "SHELL",
                "TMPDIR",
                "EDITOR",
                "PATH",
                "GITHUB_TOKEN",
                "OPENAI_API_KEY",
                "SSH_AUTH_SOCK",
                "HOME",
                "LANG",
                "LESS",
                "PAGER",
                "GOPATH",
                "EMPTY",
                "SIGNING_KEY",
                "_",
            ]
        );
        assert!(variables.contains(&(String::from("LESS"), String::from("-R"))));
        assert!(variables.contains(&(String::from("EMPTY"), String::new())));
    }

    #[test]
    fn a_value_of_several_lines_at_the_end_is_left_out_too() {
        assert_eq!(
            parse_environment("A=1\nB=first\nsecond"),
            pairs(&[("A", "1")])
        );
    }

    #[test]
    fn exports_are_what_the_startup_files_set_path_first_and_no_credential() {
        let bare = pairs(&[
            ("HOME", "/Users/sam"),
            ("SHELL", "/bin/zsh"),
            ("PATH", BARE_PATH),
            ("LANG", "fr_FR.UTF-8"),
        ]);
        let (exports, withheld) = exported(parse_environment(ENV_OUTPUT), &bare);
        assert_eq!(
            exports,
            pairs(&[
                (
                    "PATH",
                    "/opt/homebrew/bin:/Users/sam/.cargo/bin:/usr/bin:/bin"
                ),
                ("EDITOR", "nvim"),
                ("EMPTY", ""),
                ("GOPATH", "/Users/sam/go"),
                ("LESS", "-R"),
                ("PAGER", "less"),
            ])
        );
        assert_eq!(withheld, ["GITHUB_TOKEN", "OPENAI_API_KEY", "SIGNING_KEY"]);
    }

    #[test]
    fn what_one_session_activated_is_not_exported() {
        let session = pairs(&[
            ("VIRTUAL_ENV", "/work/.venv"),
            ("VIRTUAL_ENV_PROMPT", "(.venv)"),
            ("CONDA_DEFAULT_ENV", "ml"),
            ("CONDA_PREFIX", "/opt/conda/envs/ml"),
            ("_CE_CONDA", ""),
            ("GPTERMINAL_CONFIG_DIR", "/tmp/elsewhere"),
            ("NVM_BIN", "/home/sam/.nvm/versions/node/v22/bin"),
            ("PYENV_SHELL", "zsh"),
            ("STARSHIP_SHELL", "zsh"),
            ("EDITOR", "vi"),
        ]);
        let (exports, withheld) = exported(session, &[]);
        assert_eq!(exports, pairs(&[("EDITOR", "vi")]));
        assert!(withheld.is_empty());
    }

    #[test]
    fn the_bare_environment_has_the_locale_the_terminal_passed_on() {
        let env = gpterminal_core::MapEnv::new()
            .with("HOME", "/home/sam")
            .with("LANG", "en_US.UTF-8")
            .with("LC_TIME", "en_GB.UTF-8")
            .with("VIRTUAL_ENV", "/work/.venv");
        let bare = bare_environment(&env, Path::new("/bin/zsh"));
        for kept in [
            ("HOME", "/home/sam"),
            ("LANG", "en_US.UTF-8"),
            ("LC_TIME", "en_GB.UTF-8"),
            ("SHELL", "/bin/zsh"),
            ("PATH", BARE_PATH),
        ] {
            assert!(
                bare.contains(&(kept.0.to_owned(), kept.1.to_owned())),
                "{kept:?} {bare:?}"
            );
        }
        assert!(!bare.iter().any(|(name, _)| name == "VIRTUAL_ENV"));
        // So a system file's fallback for a missing locale is not taken
        // for the user's own choice.
        let answer = pairs(&[("LANG", "en_US.UTF-8"), ("LC_TIME", "en_GB.UTF-8")]);
        assert_eq!(exported(answer, &bare).0, Vec::new());
    }

    #[test]
    fn a_profile_from_a_shell_that_could_not_be_asked_says_so_and_exports_nothing() {
        let text = profile(Path::new("/bin/ksh"), &Found::default());
        assert!(
            text.contains("empty: /bin/ksh could not be asked what it exports"),
            "{text}"
        );
        assert!(!text.contains("export "), "{text}");
    }

    #[test]
    fn a_credential_is_known_by_its_value_when_its_name_says_nothing() {
        let token = "ghp_0123456789abcdefghijklmnopqrstuvwxyzAB";
        let (exports, withheld) = exported(pairs(&[("GH", token), ("NAME", "sam")]), &[]);
        assert_eq!(exports, pairs(&[("NAME", "sam")]));
        assert_eq!(withheld, ["GH"]);
    }

    #[test]
    fn aliases_are_read_from_bash_and_zsh_output() {
        let output = "\
alias ll='ls -l'
alias g=git
alias -g G='| grep'
alias -s txt=less
alias -- -='cd -'
alias ...='cd ../..'
alias greet='echo '\\''hi'\\'''
alias broken='two
lines'
alias dollar=$'a\\tb'
alias gptchat='gpterminal chat'
alias quit=exit
alias run-help=man
not an alias line";
        assert_eq!(
            parse_aliases(output),
            pairs(&[
                ("ll", "ls -l"),
                ("g", "git"),
                ("...", "cd ../.."),
                ("greet", "echo 'hi'"),
                ("run-help", "man"),
            ])
        );
    }

    #[test]
    fn the_answer_is_what_stands_between_the_markers() {
        let printed = format!(
            "welcome back\n{ENVIRONMENT_BEGINS}\nA=1\nB=2\n{ENVIRONMENT_ENDS}\nbye\n{ALIASES_BEGIN}\n{ALIASES_END}\n"
        );
        assert_eq!(
            between(&printed, ENVIRONMENT_BEGINS, ENVIRONMENT_ENDS).as_deref(),
            Some("A=1\nB=2")
        );
        assert_eq!(
            between(&printed, ALIASES_BEGIN, ALIASES_END).as_deref(),
            Some("")
        );
        assert_eq!(between("A=1\n", ENVIRONMENT_BEGINS, ENVIRONMENT_ENDS), None);
        assert_eq!(
            between(
                &format!("{ENVIRONMENT_BEGINS}\nA=1\n"),
                ENVIRONMENT_BEGINS,
                ENVIRONMENT_ENDS
            ),
            None
        );
    }

    #[test]
    fn the_profile_exports_quoted_values_and_lists_what_it_held_back() {
        let found = Found {
            exports: pairs(&[
                ("PATH", "/opt/homebrew/bin:/usr/bin"),
                ("LESS", "-R --use-color"),
                ("QUOTE", "it's"),
                ("EMPTY", ""),
            ]),
            withheld: vec![String::from("GITHUB_TOKEN")],
            aliases: Vec::new(),
            asked: true,
        };
        let text = profile(Path::new("/bin/zsh"), &found);
        assert!(
            text.contains("from what /bin/zsh exported when it started"),
            "{text}"
        );
        let exports: Vec<&str> = text
            .lines()
            .filter(|line| line.starts_with("export "))
            .collect();
        assert_eq!(
            exports,
            [
                "export PATH=/opt/homebrew/bin:/usr/bin",
                "export LESS='-R --use-color'",
                "export QUOTE='it'\\''s'",
                "export EMPTY=''",
            ]
        );
        assert!(text.contains("# export GITHUB_TOKEN=\n"), "{text}");
    }

    #[test]
    fn the_rc_of_a_bash_user_sources_bashrc_and_any_other_gets_its_aliases() {
        let bash = rc(Path::new("/bin/bash"), &Found::default());
        assert!(bash.contains("[ -f ~/.bashrc ] && . ~/.bashrc\n"), "{bash}");

        let found = Found {
            aliases: pairs(&[("ll", "ls -l"), ("greet", "echo 'hi'")]),
            ..Found::default()
        };
        let zsh = rc(Path::new("/bin/zsh"), &found);
        assert!(!zsh.contains(".bashrc"), "{zsh}");
        assert!(zsh.contains("alias ll='ls -l'\n"), "{zsh}");
        assert!(zsh.contains("alias greet='echo '\\''hi'\\'''\n"), "{zsh}");
    }
}
