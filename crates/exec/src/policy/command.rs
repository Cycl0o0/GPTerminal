//! One command, given as its words: which program it is, what it wraps,
//! and what it hands to another interpreter.

use super::inspect;
use super::options::abbreviates;
use super::paths::secret_file;
use super::walk::{Feed, Outcome, Walker, sets_expansion_options};
use super::windows;
use super::word::Arg;
use crate::decision::{Decision, Dialect};

/// What surrounds a command.
pub(super) struct Context<'a> {
    pub stdin: &'a Feed,
    /// More operands follow that the line does not show: `xargs` appends
    /// them, `find -exec` substitutes them.
    pub appended: bool,
    /// The text that `xargs -I` or `find -exec` replaces with data at run
    /// time, wherever it stands in the command's words.
    pub placeholder: Option<&'a str>,
}

/// A command whose name is known.
pub(super) struct Command<'a> {
    /// The program's base name in lower case, without `.exe`.
    pub name: &'a str,
    /// The command word as written, for messages.
    pub written: &'a str,
    /// The name when it is one a shell finds on `PATH` or in a system
    /// directory, as opposed to a file in the project.
    pub trusted: Option<&'a str>,
    pub rest: &'a [Arg],
    /// Every word, the command's own included.
    words: &'a [Arg],
}

impl Command<'_> {
    /// Every word joined by spaces, quotes removed, as 3.3 printed it.
    pub fn joined(&self) -> String {
        join(self.words)
    }
}

/// Commands that fetch from the network and can write what they got to
/// standard output.
const FETCHERS: &[&str] = &[
    "curl", "wget", "fetch", "http", "https", "xh", "curlie", "aria2c", "nc", "ncat", "netcat",
    "socat", "lynx", "w3m",
];

/// Shells whose command strings and scripts are read as POSIX shell. fish is
/// here on purpose: its grammar differs, and what does not parse needs
/// confirmation.
const SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "ksh", "ash", "mksh", "fish"];

/// Short options of a shell that change how its command string runs and
/// nothing else: no file is read for them and no other program started.
const PLAIN_SHELL_FLAGS: &str = "ceuxvf";

/// The same, among the names `-o` takes.
const PLAIN_SHELL_OPTIONS: &[&str] = &[
    "errexit", "noglob", "nounset", "pipefail", "verbose", "xtrace",
];

/// Long options of a shell that take no value and leave the command
/// string where it is. Any other may take the next word for its value
/// (`zsh --emulate sh -c ...`), and then the command is not where it seems.
const BARE_SHELL_OPTIONS: &[&str] = &[
    "debug",
    "debugger",
    "dump-po-strings",
    "dump-strings",
    "help",
    "login",
    "noediting",
    "noprofile",
    "norc",
    "posix",
    "restricted",
    "verbose",
    "version",
];

/// Short options of fish that take a value.
const FISH_VALUED_FLAGS: &str = "cCdfop";

/// How many `=` and `!` in one word are tried as the start of a command
/// string carried by an unknown program.
const MAX_CARRIED_STARTS: usize = 4;

/// Commands whose arguments name files without disclosing their content.
const SECRET_BLIND: &[&str] = &[
    "echo",
    "printf",
    "ls",
    "stat",
    "test",
    "[",
    "mkdir",
    "rmdir",
    "cd",
    "rm",
    "chmod",
    "chown",
    "chgrp",
    "touch",
    "ssh",
    "ssh-keygen",
    "ssh-add",
    "ssh-copy-id",
    "which",
    "type",
    "man",
    "basename",
    "dirname",
    "realpath",
    "readlink",
    "file",
    "du",
];

/// Directories a shell's own lookup would find a system program in.
const SYSTEM_BIN_DIRS: &[&str] = &[
    "/bin/",
    "/usr/bin/",
    "/sbin/",
    "/usr/sbin/",
    "/usr/local/bin/",
    "/opt/homebrew/bin/",
];

pub(super) fn join(args: &[Arg]) -> String {
    args.iter()
        .map(|arg| arg.shown.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The program a command word names: its base name, lower-cased because the
/// default macOS and Windows file systems find `SHUTDOWN` too, without the
/// `.exe` of Windows programs and the `=` zsh expands to a full path.
pub(super) fn program_name(written: &str) -> String {
    let base = written.rsplit('/').next().unwrap_or(written);
    let base = base.strip_prefix('=').unwrap_or(base).to_ascii_lowercase();
    match base.strip_suffix(".exe") {
        Some(stem) if !stem.is_empty() => stem.to_owned(),
        _ => base,
    }
}

fn trusted_name(written: &str) -> Option<&str> {
    if !written.contains('/') {
        return Some(written);
    }
    SYSTEM_BIN_DIRS
        .iter()
        .find_map(|dir| written.strip_prefix(dir))
        .filter(|name| !name.contains('/'))
}

fn reads_stdin_path(path: &str) -> bool {
    matches!(path, "-" | "/dev/stdin" | "/dev/fd/0" | "/proc/self/fd/0")
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// How a wrapper's own arguments are told from the command it runs.
#[derive(Debug, Clone, Copy, Default)]
struct Wrapper {
    /// Short options that take a value.
    short: &'static str,
    /// Long options that take the next word as their value.
    long: &'static [&'static str],
    /// Long options without a value whose names begin one of `long`:
    /// `--login` is itself, not `--login-class` cut short.
    bare: &'static [&'static str],
    /// Operands that come before the command: the duration of `timeout`.
    leading: usize,
    /// `NAME=value` words may come before the command.
    assignments: bool,
}

fn wrapper(name: &str) -> Option<Wrapper> {
    let plain = Wrapper::default();
    Some(match name {
        "command" | "builtin" | "nohup" | "setsid" | "noglob" | "nocorrect" | "busybox"
        | "toybox" | "and" | "or" | "not" | "-" => plain,
        "exec" => Wrapper {
            short: "a",
            ..plain
        },
        "nice" => Wrapper {
            short: "n",
            long: &["adjustment"],
            ..plain
        },
        "ionice" => Wrapper {
            short: "cnpPu",
            long: &["class", "classdata", "pid", "pgid", "uid"],
            ..plain
        },
        "timeout" => Wrapper {
            short: "sk",
            long: &["signal", "kill-after"],
            leading: 1,
            ..plain
        },
        "stdbuf" => Wrapper {
            short: "ioe",
            long: &["input", "output", "error"],
            ..plain
        },
        "time" => Wrapper {
            short: "fo",
            long: &["format", "output"],
            ..plain
        },
        "caffeinate" => Wrapper {
            short: "tw",
            ..plain
        },
        "repeat" | "chroot" => Wrapper {
            leading: 1,
            ..plain
        },
        "xargs" => Wrapper {
            short: "IELnPsdaJRS",
            // `--max-lines`, `--eof` and `--replace` take a value only
            // when it is attached with `=`.
            long: &[
                "max-args",
                "max-procs",
                "max-chars",
                "arg-file",
                "delimiter",
                "process-slot-var",
            ],
            ..plain
        },
        "env" => Wrapper {
            short: "uCS",
            long: &["unset", "chdir", "split-string"],
            assignments: true,
            ..plain
        },
        "sudo" => Wrapper {
            short: "acughpCDRTrtU",
            long: &[
                "auth-type",
                "login-class",
                "user",
                "group",
                "host",
                "prompt",
                "close-from",
                "chdir",
                "chroot",
                "command-timeout",
                "role",
                "type",
                "other-user",
            ],
            bare: &["login"],
            assignments: true,
            ..plain
        },
        "doas" => Wrapper {
            short: "uC",
            ..plain
        },
        "pkexec" => Wrapper {
            long: &["user"],
            ..plain
        },
        "runuser" => Wrapper {
            short: "ugG",
            long: &["user", "group", "supp-group"],
            ..plain
        },
        _ => return None,
    })
}

impl Wrapper {
    /// The words after the wrapper's own: the command it runs. `None` when
    /// a word computed at run time hides where that command starts.
    fn wrapped<'a>(&self, rest: &'a [Arg]) -> Option<&'a [Arg]> {
        let mut index = 0;
        let mut leading = self.leading;
        let mut options_ended = false;
        while let Some(arg) = rest.get(index) {
            let text = arg.literal()?;
            if !options_ended && text == "--" {
                options_ended = true;
            } else if !options_ended && text.starts_with("--") {
                let given = &text[2..];
                let takes_value = self.long.iter().any(|name| abbreviates(given, name));
                if takes_value && !self.bare.contains(&given) {
                    index += 1;
                }
            } else if !options_ended && text.len() > 1 && text.starts_with('-') {
                let cluster = &text[1..];
                // The value of the last option in the word is the next word.
                if cluster
                    .find(|flag| self.short.contains(flag))
                    .is_some_and(|at| at + 1 == cluster.len())
                {
                    index += 1;
                }
            } else if self.assignments && is_assignment(text) {
            } else if leading > 0 {
                leading -= 1;
            } else {
                break;
            }
            index += 1;
        }
        Some(&rest[index.min(rest.len())..])
    }
}

impl Walker<'_> {
    /// Judges one command given as its words.
    pub(super) fn argv(&mut self, args: &[Arg], context: &Context<'_>) -> Outcome {
        let Some((first, rest)) = args.split_first() else {
            return Outcome::inspecting();
        };
        // A pattern in the command position names whatever file it matches;
        // `[` alone is the test command.
        let named = first
            .literal()
            .filter(|text| *text == "[" || !(first.glob || first.group));
        // With `xargs -I{} {}` the name is whatever the input says.
        let named = named.filter(|text| {
            !context
                .placeholder
                .is_some_and(|placeholder| text.contains(placeholder))
        });
        let Some(written) = named else {
            self.findings.confirm(format!(
                "command name is computed at run time: {}",
                first.shown
            ));
            return Outcome::opaque();
        };
        let name = program_name(written);
        let command = Command {
            name: &name,
            written,
            trusted: trusted_name(written),
            rest,
            words: args,
        };
        if self.was_created(written) {
            self.findings.confirm(format!(
                "runs a file created by the same command line: {written}"
            ));
        }
        let Some(outcome) = self.deeper(|walker| walker.dispatch(&command, context)) else {
            return Outcome::opaque();
        };
        // A trial only asks whether the words would be refused.
        if !self.probing && !outcome.judged_arguments && !SECRET_BLIND.contains(&command.name) {
            for reading in rest.iter().flat_map(Arg::readings) {
                if secret_file(reading) {
                    self.findings
                        .confirm(format!("reads secret file: {reading}"));
                }
            }
        }
        // A name with a directory in front runs the file found there, in
        // the project as likely as anywhere: `./nice` and `./sh` are not
        // the wrapper and the shell their names promise.
        Outcome {
            inspects: outcome.inspects && command.trusted.is_some(),
            ..outcome
        }
    }

    fn dispatch(&mut self, command: &Command<'_>, context: &Context<'_>) -> Outcome {
        if command
            .trusted
            .is_some_and(|name| inspect::version_query(name, command.rest))
        {
            return Outcome::inspecting();
        }
        if let Some(outcome) = self.destructive(command, context) {
            // What these commands do depends on their arguments, so none
            // is proved harmless while some are still to come.
            return Outcome {
                inspects: outcome.inspects && !context.appended,
                ..outcome
            };
        }
        match command.name {
            "sudo" | "doas" | "pkexec" => {
                self.findings
                    .confirm(format!("privilege escalation via {}", command.name));
                // `sudo -s` and `sudo -i` with no command are a root shell
                // that reads its commands from standard input.
                let asks_for_shell = command.rest.iter().filter_map(Arg::literal).any(|word| {
                    match word.strip_prefix("--") {
                        Some(long) => abbreviates(long, "shell") || abbreviates(long, "login"),
                        None => word.starts_with('-') && word.contains(['s', 'i']),
                    }
                });
                let runs_nothing = wrapper(command.name)
                    .and_then(|spec| spec.wrapped(command.rest))
                    .is_some_and(<[Arg]>::is_empty);
                if asks_for_shell && runs_nothing {
                    self.commands_from_stdin(command, context, true);
                }
                self.wrapped(command, context)
            }
            "su" | "runuser" => {
                self.findings
                    .confirm(format!("privilege escalation via {}", command.name));
                // `runuser -u user command`: the command follows as words.
                let names_user = command.rest.iter().filter_map(Arg::literal).any(|word| {
                    word.starts_with("-u")
                        || word.strip_prefix("--").is_some_and(|long| {
                            abbreviates(long.split('=').next().unwrap_or(long), "user")
                        })
                });
                if command.name == "runuser" && names_user {
                    return Outcome {
                        inspects: false,
                        ..self.wrapped(command, context)
                    };
                }
                if !self.switch_user(command, context) {
                    self.commands_from_stdin(command, context, true);
                }
                Outcome::delegated(false)
            }
            "cd" => {
                self.change_directory(command.rest);
                self.other(command, context)
            }
            "pushd" => {
                // With a directory `pushd` goes there; with nothing or a
                // number it goes somewhere the line does not say.
                match command.rest {
                    [target] if !target.shown.starts_with(['+', '-']) => {
                        self.change_directory(command.rest);
                    }
                    _ => self.cwd = None,
                }
                self.other(command, context)
            }
            "popd" => {
                self.cwd = None;
                self.other(command, context)
            }
            "alias" => {
                // zsh expands aliases in what it reads after their
                // definition, so the value is code.
                for definition in command.rest.iter().filter_map(Arg::literal) {
                    if let Some((_, value)) = definition.split_once('=') {
                        let (findings, _) = self.nested_code(value, &Feed::Unknown);
                        self.findings.absorb(findings);
                    }
                }
                Outcome::delegated(false)
            }
            "env" => self.env(command, context),
            "command"
                if command
                    .rest
                    .first()
                    .is_some_and(|arg| arg.is("-v") || arg.is("-V")) =>
            {
                // A lookup: prints where the name resolves, runs nothing.
                Outcome::delegated(command.rest.iter().all(|arg| arg.fixed))
            }
            "exec" if command.rest.is_empty() && !context.appended => Outcome::inspecting(),
            "xargs" => {
                let runs_echo = wrapper("xargs")
                    .and_then(|spec| spec.wrapped(command.rest))
                    .is_some_and(<[Arg]>::is_empty);
                if runs_echo {
                    return Outcome::delegated(true);
                }
                let appended = Context {
                    stdin: context.stdin,
                    appended: true,
                    placeholder: xargs_placeholder(command.rest),
                };
                self.wrapped(command, &appended)
            }
            // These change more than the command they run: nohup writes
            // `nohup.out`, time can write a report, and chroot makes every
            // program name mean a file under another root.
            "nohup" | "time" | "chroot" => Outcome {
                inspects: false,
                ..self.wrapped(command, context)
            },
            name if wrapper(name).is_some() => self.wrapped(command, context),
            "eval" => {
                let words = match command.rest {
                    [first, words @ ..] if first.is("--") => words,
                    words => words,
                };
                // `xargs eval`: the input is the code.
                match context.stdin {
                    Feed::Fetched(fetcher) if context.appended => self.findings.deny(format!(
                        "{} executes text fetched by {fetcher}",
                        command.written
                    )),
                    _ if context.appended => self.findings.confirm(format!(
                        "{} runs text supplied at run time: {}",
                        command.written,
                        command.joined()
                    )),
                    _ => {}
                }
                if words.is_empty() {
                    return Outcome::delegated(!context.appended);
                }
                self.code_string(&joined_code(words), context, command.written)
            }
            // These take the commands to run later from standard input.
            "at" | "batch" => {
                self.commands_from_stdin(command, context, true);
                Outcome::opaque()
            }
            "source" | "." => self.source(command, context),
            "ssh" => self.ssh(command, context),
            "trap" => {
                let operands: Vec<&Arg> = command
                    .rest
                    .iter()
                    .filter(|arg| !arg.literal().is_some_and(|text| text.starts_with('-')))
                    .collect();
                match operands.as_slice() {
                    [handler, _, ..] if !handler.is("") => {
                        self.code_string(handler, context, command.written)
                    }
                    _ => Outcome::delegated(false),
                }
            }
            "watch" => self.watch(command, context),
            "cmd" | "powershell" | "pwsh" => self.windows_shell(command, context),
            name if SHELLS.contains(&name) => self.shell(command, context),
            name if inline_code_options(name).is_some() => self.interpreter(command, context),
            name if FETCHERS.contains(&name) => self.fetch(command),
            _ => self.other(command, context),
        }
    }

    /// Judges the command a wrapper runs.
    fn wrapped(&mut self, command: &Command<'_>, context: &Context<'_>) -> Outcome {
        let spec = wrapper(command.name).unwrap_or_default();
        match spec.wrapped(command.rest) {
            // `xargs nice`: the words still to come start with the command.
            Some([]) if context.appended => {
                self.findings.confirm(format!(
                    "{} runs a command named at run time: {}",
                    command.written,
                    command.joined()
                ));
                Outcome::delegated(false)
            }
            Some(inner) => {
                let outcome = self.argv(inner, context);
                Outcome {
                    judged_arguments: true,
                    ..outcome
                }
            }
            None => {
                self.findings.confirm(format!(
                    "cannot tell which command {} runs: {}",
                    command.written,
                    command.joined()
                ));
                Outcome::delegated(false)
            }
        }
    }

    /// `su` and `runuser`: the command is a string after `-c`. Returns
    /// whether there was one; without it they start a shell.
    fn switch_user(&mut self, command: &Command<'_>, context: &Context<'_>) -> bool {
        let mut given = false;
        let mut words = command.rest.iter();
        while let Some(arg) = words.next() {
            let Some(text) = arg.literal() else { continue };
            let attached = ["--command=", "--session-command="]
                .into_iter()
                .find_map(|option| text.strip_prefix(option));
            if let Some(code) = attached {
                given = true;
                self.code_string(&Arg::fixed(code), context, command.written);
            } else if matches!(text, "-c" | "--command" | "--session-command")
                && let Some(code) = words.next()
            {
                given = true;
                self.code_string(code, context, command.written);
            }
        }
        given
    }

    fn env(&mut self, command: &Command<'_>, context: &Context<'_>) -> Outcome {
        // `-S` hands env one string to split into the command.
        let mut words = command.rest.iter();
        while let Some(arg) = words.next() {
            let Some(text) = arg.literal() else { break };
            if !text.starts_with('-') {
                break;
            }
            let attached = text
                .strip_prefix("--split-string=")
                .or_else(|| text.strip_prefix("-S").filter(|rest| !rest.is_empty()));
            if let Some(code) = attached {
                return self.code_string(&Arg::fixed(code), context, command.written);
            }
            if matches!(text, "-S" | "--split-string") {
                return match words.next() {
                    Some(code) => self.code_string(code, context, command.written),
                    None => Outcome::delegated(false),
                };
            }
        }

        let spec = wrapper("env").unwrap_or_default();
        match spec.wrapped(command.rest) {
            Some([]) => {
                self.findings.confirm(format!(
                    "prints environment variables, which may hold secrets: {}",
                    command.joined()
                ));
                Outcome::delegated(false)
            }
            Some(inner) => {
                let own = &command.rest[..command.rest.len() - inner.len()];
                let outcome = self.argv(inner, context);
                // A variable set for the command, or an option of env, may
                // change what the command does.
                Outcome::delegated(outcome.inspects && own.is_empty())
            }
            None => {
                self.findings.confirm(format!(
                    "cannot tell which command {} runs: {}",
                    command.written,
                    command.joined()
                ));
                Outcome::delegated(false)
            }
        }
    }

    /// Judges shell source handed to a command as an argument.
    pub(super) fn code_string(
        &mut self,
        code: &Arg,
        context: &Context<'_>,
        runner: &str,
    ) -> Outcome {
        // A string with a placeholder in it is not the string that will run.
        let known = code.literal().filter(|text| {
            !context
                .placeholder
                .is_some_and(|placeholder| text.contains(placeholder))
        });
        if let Some(fetcher) = &code.fetched_by {
            self.findings
                .deny(format!("{runner} executes code fetched by {fetcher}"));
        } else if let Some(text) = known {
            let (findings, fetcher) = self.nested_code(text, context.stdin);
            self.findings.absorb(findings);
            return Outcome {
                inspects: true,
                fetch: fetcher,
                judged_arguments: true,
                ..Outcome::default()
            };
        } else if let Feed::Fetched(fetcher) = context.stdin {
            // `curl x | while read line; do sh -c "$line"; done`
            self.findings
                .deny(format!("{runner} executes text fetched by {fetcher}"));
        } else {
            self.findings.confirm(format!(
                "runs a command string computed at run time: {}",
                code.shown
            ));
        }
        Outcome::delegated(false)
    }

    /// Judges a program that will read its commands from standard input.
    /// `shell` says the commands are shell, which the policy can read when
    /// it can see them.
    fn commands_from_stdin(&mut self, command: &Command<'_>, context: &Context<'_>, shell: bool) {
        match context.stdin {
            Feed::Fetched(fetcher) => self.findings.deny(format!(
                "piping {fetcher} into {} executes remote code",
                command.written
            )),
            Feed::Text(script) if shell => {
                let (findings, _) = self.nested_code(script, &Feed::Unknown);
                self.findings.absorb(findings);
            }
            // `base64 -d | sh`, `sed ... | sh`: commands the line does not
            // show.
            Feed::Piped(producer) if shell => self.findings.confirm(format!(
                "{} runs commands written by {producer}, which the policy cannot read",
                command.written
            )),
            Feed::Text(_) | Feed::Piped(_) | Feed::Unknown => {}
        }
    }

    /// Judges a script file handed to an interpreter.
    fn script(&mut self, script: &Arg, command: &Command<'_>, context: &Context<'_>) {
        if let Some(fetcher) = &script.fetched_by {
            self.findings.deny(format!(
                "{} executes code fetched by {fetcher}",
                command.written
            ));
            return;
        }
        match script.literal() {
            Some(path) if self.was_created(path) => self.findings.confirm(format!(
                "runs a file created by the same command line: {path}"
            )),
            Some(path) if !reads_stdin_path(path) => {}
            // Standard input by name, or a word only the shell will know,
            // which may well name it.
            _ => {
                let shell =
                    SHELLS.contains(&command.name) || matches!(command.name, "source" | ".");
                self.commands_from_stdin(command, context, shell);
            }
        }
    }

    fn shell(&mut self, command: &Command<'_>, context: &Context<'_>) -> Outcome {
        let fish = command.name == "fish";
        let rest = command.rest;
        if sets_expansion_options(rest) {
            self.rereads = true;
            self.findings.mutates();
            self.findings.confirm(format!(
                "{} started with options that change how it expands words",
                command.name
            ));
        }
        let mut index = 0;
        // `-c`: the first word that is not an option is the command string.
        // A shell goes on reading options after it: `sh -c -- 'code'`,
        // `bash -c -o pipefail 'code'`.
        let mut takes_string = false;
        // `-s`: commands come from standard input whatever else is named.
        let mut from_stdin = false;
        // Every option so far only changes how the command string runs.
        let mut plain = true;
        // An option the policy does not know may have taken a word.
        let mut unsure = false;
        // Command strings that follow their option directly: fish's `-c`
        // and `-C`, and the long forms.
        let mut strings: Vec<Arg> = Vec::new();
        while let Some(arg) = rest.get(index) {
            let Some(text) = arg.literal() else { break };
            index += 1;
            if text == "--" || text == "-" {
                break;
            }
            if let Some(long) = text.strip_prefix("--") {
                let (name, attached) = match long.split_once('=') {
                    Some((name, value)) => (name, Some(Arg::fixed(value))),
                    None => (long, None),
                };
                let mut value = || {
                    attached.clone().or_else(|| {
                        index += 1;
                        rest.get(index - 1).cloned()
                    })
                };
                match name {
                    "norc" | "noprofile" => {}
                    // A file the shell runs before anything else.
                    "rcfile" | "init-file" => {
                        plain = false;
                        if let Some(file) = value() {
                            self.script(&file, command, context);
                        }
                    }
                    "command" | "init-command" => {
                        plain &= name == "command";
                        strings.push(value().unwrap_or_else(|| Arg::computed("")));
                    }
                    _ => {
                        plain = false;
                        unsure |= attached.is_none() && !BARE_SHELL_OPTIONS.contains(&name);
                    }
                }
            } else if text.len() > 1 && text.starts_with(['-', '+']) {
                let flags = &text[1..];
                let sets = text.starts_with('-');
                let fish_value = valued_flag(flags, FISH_VALUED_FLAGS).filter(|_| fish && sets);
                if let Some((flag, attached)) = fish_value {
                    let value = if attached.is_empty() {
                        index += 1;
                        rest.get(index - 1).cloned()
                    } else {
                        Some(Arg::fixed(attached))
                    };
                    if matches!(flag, 'c' | 'C') {
                        strings.push(value.unwrap_or_else(|| Arg::computed("")));
                    }
                    plain &= text == "-c";
                    continue;
                }
                takes_string |= sets && flags.contains('c');
                from_stdin |= sets && flags.contains('s');
                plain &= sets
                    && flags
                        .chars()
                        .all(|flag| PLAIN_SHELL_FLAGS.contains(flag) || flag == 'o');
                // `-o name`, once for every `o` in the word. A word that
                // starts like an option is not a name: zsh also takes the
                // name attached, and then the next word is an option.
                for _ in flags.matches(['o', 'O']) {
                    match rest.get(index).and_then(Arg::literal) {
                        Some(name) if !name.starts_with(['-', '+']) => {
                            plain &= PLAIN_SHELL_OPTIONS.contains(&name);
                            index += 1;
                        }
                        _ => plain = false,
                    }
                }
            } else {
                index -= 1;
                break;
            }
        }

        let mut outcome = None;
        for code in &strings {
            outcome = Some(self.code_string(code, context, command.written));
        }
        if takes_string {
            // With no string in sight the caller supplies it:
            // `xargs sh -c`.
            let unseen = Arg::computed("");
            let code = rest.get(index).unwrap_or(&unseen);
            outcome = Some(self.code_string(code, context, command.written));
        }
        // A word the shell computes may turn out to be `-c`, and the word
        // after an option the policy does not know may be its value: either
        // way the code is not where it seems to be.
        let hidden = match rest.get(index) {
            Some(operand) => unsure || (!operand.fixed && index + 1 < rest.len() && !takes_string),
            None => false,
        };
        if hidden {
            self.findings.confirm(format!(
                "cannot tell which command {} runs: {}",
                command.written,
                command.joined()
            ));
        }
        if let Some(outcome) = outcome {
            return Outcome {
                inspects: outcome.inspects && plain,
                ..outcome
            };
        }
        match rest.get(index) {
            Some(_) if hidden => {}
            Some(script) if !from_stdin => self.script(script, command, context),
            _ => self.commands_from_stdin(command, context, true),
        }
        Outcome::delegated(false)
    }

    /// python, perl, ruby, node and the like. Their code is not shell and is
    /// not read; what is judged is where it comes from.
    fn interpreter(&mut self, command: &Command<'_>, context: &Context<'_>) -> Outcome {
        let (inline, valued) = inline_code_options(command.name).unwrap_or_default();
        let rest = match command.rest {
            // `deno run -`: the subcommand is not the script.
            [first, rest @ ..] if matches!(command.name, "deno" | "bun") && first.is("run") => rest,
            rest => rest,
        };
        let mut script = None;
        // Standard input is the program unless the words prove otherwise:
        // code given inline, or a script named first. A plain word after
        // options the policy does not know may be an option's value.
        let mut code_elsewhere = false;
        // Code on the command line, which the policy does not read. A
        // module named with `-m` is an installed program, not such code.
        let mut unread_code = false;
        // The word before was an option that may take a word for its
        // value: `-X dev`, `--require module`.
        let mut may_be_value = false;
        for (index, arg) in rest.iter().enumerate() {
            match arg.literal() {
                Some(text) if text.len() > 1 && text.starts_with('-') => {
                    // Flags cluster until one takes the rest of the word as
                    // its value: perl's `-MFile::Temp` holds no `-e`.
                    let flags = if text.starts_with("--") {
                        ""
                    } else {
                        &text[1..]
                    };
                    may_be_value = match flags.chars().next_back() {
                        Some(last) => valued.contains(last),
                        None => !text.contains('='),
                    };
                    let found = flags
                        .char_indices()
                        .take_while(|(_, flag)| !valued.contains(*flag))
                        .find(|(_, flag)| inline.contains(*flag));
                    if let Some((at, flag)) = found {
                        code_elsewhere = true;
                        unread_code = flag != 'm';
                        // The code is the rest of the word or the next one.
                        let follows = flags[at + flag.len_utf8()..].is_empty();
                        let fetcher = rest
                            .get(index + 1)
                            .filter(|_| follows)
                            .and_then(|code| code.fetched_by.as_ref());
                        if let Some(fetcher) = fetcher {
                            self.findings.deny(format!(
                                "{} executes code fetched by {fetcher}",
                                command.written
                            ));
                        }
                        break;
                    }
                }
                // Not the script for certain: the options go on behind it.
                _ if std::mem::take(&mut may_be_value) => {
                    script.get_or_insert(arg);
                }
                _ => {
                    script.get_or_insert(arg);
                    code_elsewhere = index == 0 && arg.fixed;
                    break;
                }
            }
        }
        match script {
            Some(script) if code_elsewhere || !script.fixed => {
                self.script(script, command, context);
            }
            _ if code_elsewhere => {
                if let (true, Feed::Fetched(fetcher)) = (unread_code, context.stdin) {
                    self.findings.confirm(format!(
                        "{} runs code the policy does not read on what {fetcher} fetched",
                        command.written
                    ));
                }
            }
            _ => self.commands_from_stdin(command, context, false),
        }
        Outcome::opaque()
    }

    fn source(&mut self, command: &Command<'_>, context: &Context<'_>) -> Outcome {
        if let Some(file) = command.rest.first() {
            self.script(file, command, context);
        }
        Outcome::opaque()
    }

    fn ssh(&mut self, command: &Command<'_>, context: &Context<'_>) -> Outcome {
        let spec = Wrapper {
            short: "bcDEeFIiJLlmOopQRSWw",
            // The host.
            leading: 1,
            ..Wrapper::default()
        };
        match spec.wrapped(command.rest) {
            Some([]) if !context.appended => Outcome::opaque(),
            Some(remote) => {
                let mut code = joined_code(remote);
                // `xargs ssh host`: the input is the rest of the command.
                code.fixed &= !context.appended;
                // The paths in it are paths on the other machine.
                let here = self.findings.outside.len();
                self.code_string(&code, context, command.written);
                self.findings.outside.truncate(here);
                Outcome::delegated(false)
            }
            None => {
                self.findings.confirm(format!(
                    "cannot tell which command {} runs: {}",
                    command.written,
                    command.joined()
                ));
                Outcome::delegated(false)
            }
        }
    }

    fn watch(&mut self, command: &Command<'_>, context: &Context<'_>) -> Outcome {
        let spec = Wrapper {
            short: "n",
            long: &["interval"],
            ..Wrapper::default()
        };
        let exec = command
            .rest
            .iter()
            .any(|arg| arg.is("-x") || arg.is("--exec"));
        match spec.wrapped(command.rest) {
            Some([]) | None => Outcome::delegated(false),
            Some(inner) if exec => self.argv(inner, context),
            // Without `-x`, watch hands its arguments to `sh -c`.
            Some(inner) => self.code_string(&joined_code(inner), context, command.written),
        }
    }

    /// `cmd /c ...` and `powershell -Command ...` inside a POSIX line.
    fn windows_shell(&mut self, command: &Command<'_>, context: &Context<'_>) -> Outcome {
        let dialect = if command.name == "cmd" {
            Dialect::Cmd
        } else {
            Dialect::PowerShell
        };
        let position = command.rest.iter().position(|arg| {
            arg.literal().is_some_and(|text| {
                let option = text.to_ascii_lowercase();
                match dialect {
                    Dialect::Cmd => matches!(option.as_str(), "/c" | "/k"),
                    _ => option.len() > 1 && "-command".starts_with(&option),
                }
            })
        });
        match position {
            Some(at) => {
                let code = joined_code(&command.rest[at + 1..]);
                match code.literal() {
                    Some(text) => {
                        windows::judge(text, dialect, self.depth + 1, &mut self.findings);
                    }
                    None => self.findings.confirm(format!(
                        "runs a command string computed at run time: {}",
                        code.shown
                    )),
                }
            }
            None if dialect == Dialect::PowerShell => {
                let encoded = command.rest.iter().any(|arg| {
                    arg.literal().is_some_and(|text| {
                        let option = text.to_ascii_lowercase();
                        option.len() > 1 && "-encodedcommand".starts_with(&option)
                    })
                });
                if encoded {
                    self.findings.confirm(format!(
                        "runs an encoded PowerShell command: {}",
                        command.joined()
                    ));
                } else if command.rest.is_empty() {
                    self.commands_from_stdin(command, context, false);
                }
            }
            None => {}
        }
        Outcome::delegated(false)
    }

    fn fetch(&mut self, command: &Command<'_>) -> Outcome {
        let fetched = Outcome {
            fetch: Some(command.written.to_owned()),
            ..Outcome::default()
        };
        if !matches!(command.name, "curl" | "wget" | "aria2c") {
            return fetched;
        }
        let mut saved: Vec<Arg> = Vec::new();
        let mut remote_name = false;
        let mut urls: Vec<&str> = Vec::new();
        let mut words = command.rest.iter();
        while let Some(arg) = words.next() {
            let Some(text) = arg.literal() else { continue };
            if let Some(long) = text.strip_prefix("--") {
                // `--output`, wget's `--output-document` and aria2c's
                // `--out`, in full or abbreviated.
                let (name, attached) = match long.split_once('=') {
                    Some((name, file)) => (name, Some(file)),
                    None => (long, None),
                };
                if abbreviates(name, "output-document") {
                    match attached {
                        Some(file) => saved.push(Arg::fixed(file)),
                        None => saved.extend(words.next().cloned()),
                    }
                } else if name.len() > "remote".len() && abbreviates(name, "remote-name") {
                    remote_name = true;
                }
            } else if text.len() > 1 && text.starts_with('-') {
                let cluster = &text[1..];
                // curl saves with `-o file`, wget with `-O file`; curl's
                // `-O` keeps the remote name.
                let output_flag = if command.name == "wget" { 'O' } else { 'o' };
                remote_name |= command.name == "curl" && cluster.contains('O');
                if let Some(at) = cluster.find(output_flag) {
                    let attached = &cluster[at + 1..];
                    if attached.is_empty() {
                        saved.extend(words.next().cloned());
                    } else {
                        saved.push(Arg::fixed(attached));
                    }
                }
            } else {
                urls.push(text);
            }
        }
        // wget and aria2c save under the remote name unless told otherwise.
        let keeps_remote_name =
            remote_name || (matches!(command.name, "wget" | "aria2c") && saved.is_empty());
        if keeps_remote_name {
            saved.extend(urls.iter().map(|url| Arg::fixed(remote_file_name(url))));
        }
        for file in &saved {
            if file.is("-") {
                continue;
            }
            self.write_to(file, command.name);
            self.created.extend(file.literal().map(str::to_owned));
        }
        fetched
    }

    fn other(&mut self, command: &Command<'_>, context: &Context<'_>) -> Outcome {
        let proven = command
            .trusted
            .is_some_and(|name| inspect::inspects(name, command.rest, context.appended));
        if proven || inspect::known(command.name) {
            // What `echo` prints is its words only when it is given no
            // option and no escape to interpret; `printf` only when its
            // format is the whole text.
            let without = |arg: &Arg, special: &[char]| {
                arg.literal().is_some_and(|text| !text.contains(special))
            };
            let no_option = !command
                .rest
                .first()
                .is_some_and(|first| first.shown.starts_with('-'));
            let prints = no_option
                && match command.name {
                    "echo" => command.rest.iter().all(|arg| without(arg, &['\\'])),
                    "printf" => matches!(command.rest, [format] if without(format, &['\\', '%'])),
                    _ => false,
                };
            return Outcome {
                inspects: proven,
                text: prints.then(|| join(command.rest)),
                ..Outcome::default()
            };
        }
        if !self.probing {
            self.suspect_wrapper(command);
        }
        Outcome::opaque()
    }

    /// A program the policy does not know, given a command it would refuse:
    /// as its last words (`strace shutdown now`, `parallel rm -rf ::: /`) or
    /// as one word that holds a command line (`script -c 'shutdown now'`,
    /// `tar --to-command='rm -rf /'`, `vim -c ':!rm -rf /'`). The program
    /// may well run that command, so the line needs confirmation.
    fn suspect_wrapper(&mut self, command: &Command<'_>) {
        let alone = Context {
            stdin: &Feed::Unknown,
            appended: false,
            placeholder: None,
        };
        for (index, arg) in command.rest.iter().enumerate() {
            let Some(text) = arg.literal() else { continue };
            let tail = &command.rest[index..];
            let refused = if self.refuses(|trial| drop(trial.argv(tail, &alone))) {
                Some(join(tail))
            } else {
                carried_code(text)
                    .find(|code| self.refuses(|trial| trial.read(code, &Feed::Unknown)))
                    .map(str::to_owned)
            };
            if let Some(refused) = refused {
                self.findings.confirm(format!(
                    "{} may run a command the policy denies: {refused}",
                    command.written
                ));
                return;
            }
        }
    }

    /// Whether the policy would refuse what `trial` judges, here and now.
    fn refuses(&self, trial: impl FnOnce(&mut Walker<'_>)) -> bool {
        let mut walker = self.nested();
        walker.probing = true;
        trial(&mut walker);
        walker.findings.decision == Decision::Denied
    }
}

/// The parts of one word that may be a command line: the word itself when
/// it holds several words, and what follows an `=` or a `!` in it
/// (`--to-command=rm -rf /`, `exec=...`, vim's `:!command`).
fn carried_code(word: &str) -> impl Iterator<Item = &str> {
    let holds_words = word.contains(char::is_whitespace);
    let starts = word
        .match_indices(['=', '!'])
        .take(MAX_CARRIED_STARTS)
        .map(|(at, _)| &word[at + 1..]);
    std::iter::once(word)
        .chain(starts)
        .filter(move |_| holds_words)
}

/// The first option in a cluster of short options that takes a value, and
/// what follows it in the same word.
fn valued_flag<'t>(cluster: &'t str, valued: &str) -> Option<(char, &'t str)> {
    cluster
        .char_indices()
        .find(|(_, flag)| valued.contains(*flag))
        .map(|(at, flag)| (flag, &cluster[at + flag.len_utf8()..]))
}

/// The text xargs was told to replace with each input item: the value of
/// `-I`, `-J` or `--replace`, or `{}` where the option has that default.
fn xargs_placeholder(rest: &[Arg]) -> Option<&str> {
    // Options whose value is the next word and has nothing to do with
    // replacing.
    const VALUED: [&str; 9] = ["-n", "-P", "-L", "-s", "-E", "-d", "-a", "-R", "-S"];
    let mut words = rest.iter().map_while(Arg::literal);
    while let Some(word) = words.next() {
        match word {
            "-I" | "-J" => return words.next(),
            "-i" | "--replace" => return Some("{}"),
            _ if VALUED.contains(&word) => {
                words.next();
            }
            _ => {
                let attached = ["--replace=", "-I", "-J", "-i"]
                    .into_iter()
                    .find_map(|option| word.strip_prefix(option));
                if attached.is_some() {
                    return attached;
                }
                if !word.starts_with('-') {
                    // The command xargs runs starts here.
                    return None;
                }
            }
        }
    }
    None
}

/// The words of a command string joined the way `eval` and `ssh` join them.
pub(super) fn joined_code(words: &[Arg]) -> Arg {
    Arg {
        shown: join(words),
        fixed: words.iter().all(|word| word.fixed),
        substitution: words.iter().any(|word| word.substitution),
        fetched_by: words.iter().find_map(|word| word.fetched_by.clone()),
        ..Arg::default()
    }
}

/// For a known interpreter: the short options with which it takes its
/// program from the command line instead of a file or standard input, and
/// the short options that take the rest of their word as a value.
fn inline_code_options(name: &str) -> Option<(&'static str, &'static str)> {
    let versioned = |family: &str| {
        name.strip_prefix(family)
            .is_some_and(|version| version.chars().all(|c| c.is_ascii_digit() || c == '.'))
    };
    if versioned("python") || versioned("pypy") {
        Some(("cm", "WXQ"))
    } else if versioned("perl") {
        Some(("eE", "MmIxF"))
    } else if versioned("ruby") {
        Some(("e", "IrCEFKx"))
    } else if versioned("lua") || matches!(name, "osascript" | "rscript") {
        Some(("e", "l"))
    } else if matches!(name, "tclsh" | "wish") {
        Some(("", ""))
    } else if matches!(name, "node" | "nodejs" | "deno" | "bun") {
        Some(("ep", "r"))
    } else if versioned("php") {
        Some(("r", "dczf"))
    } else {
        None
    }
}

/// The file name a fetcher gives a download when it keeps the remote one.
fn remote_file_name(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let path = path.split_once("://").map_or(path, |(_, rest)| rest);
    match path.split_once('/').map(|(_, file)| file) {
        Some(file) if !file.is_empty() && !file.ends_with('/') => {
            file.rsplit('/').next().unwrap_or(file).to_owned()
        }
        _ => "index.html".to_owned(),
    }
}
