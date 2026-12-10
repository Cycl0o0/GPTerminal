//! What this machine says about a topic, gathered before any model is
//! asked: which words of the topic are programs here, what their own
//! documentation says, and which flavour of the core tools is installed.
//! The lesson is then written from that, not from what a model remembers
//! of some other version.
//!
//! Scouting reads; it does not try anything out. A program named in the
//! topic is looked up on `PATH` and in the manual. Only when it has no
//! manual page is it started at all, as `<name> --help`, and only when the
//! local policy allows that exact line without asking.

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use gpterminal_core::SystemInfo;
use gpterminal_core::fsutil;
use gpterminal_core::system::{UNKNOWN_SHELL, one_line};
use gpterminal_exec::{
    Authorized, Consent, Interpreter, Policy, Program, Runner, Stdin, find_program,
};
use tokio_util::sync::CancellationToken;

#[cfg(test)]
mod tests;

/// How many programs of a topic are documented.
const MAX_COMMANDS: usize = 3;
/// How many characters of one program's documentation the model is shown.
pub const MAX_DOC_CHARS: usize = 8_000;
const NAME_CHARS: usize = 400;
const SYNOPSIS_CHARS: usize = 1_600;
/// The head of a description that is followed by a section of options.
const DESCRIPTION_HEAD_CHARS: usize = 1_500;
const CUT: &str = "[...]";

const MANUAL_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_MANUAL_BYTES: usize = 1024 * 1024;

/// Core tools whose `--version` tells the userland apart: GNU's name GNU,
/// BusyBox names itself, a BSD one only complains. The first that the topic
/// does not name is asked: scouting runs the topic's own commands as
/// `--help` or not at all.
const USERLAND_PROBES: [&str; 3] = ["ls", "cat", "wc"];

/// Programs whose `--help` is never tried: several implementations of them
/// take any argument as the order to act.
const NEVER_STARTED: [&str; 7] = [
    "reboot", "halt", "poweroff", "shutdown", "init", "telinit", "kexec",
];

/// Words that are grammar in a phrase far more often than they are the
/// command of the same name (`last`, `more`, `which`, `at` all exist). In a
/// topic of several words they are looked up only when no other word is a
/// program; a topic of one word is always taken as a command.
const GRAMMAR_WORDS: &[&str] = &[
    "a", "all", "an", "and", "any", "are", "as", "at", "be", "by", "can", "do", "does", "down",
    "first", "for", "from", "how", "i", "if", "in", "into", "is", "it", "its", "last", "less",
    "me", "more", "most", "my", "next", "no", "not", "of", "off", "on", "or", "out", "over",
    "some", "that", "the", "this", "to", "up", "what", "when", "where", "which", "who", "with",
];

/// The flavour of the core tools (`ls`, `sed`, `tar`), which decides the
/// flags they take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Userland {
    Gnu,
    Bsd,
    BusyBox,
}

impl Userland {
    fn describe(self) -> &'static str {
        match self {
            Userland::Gnu => "GNU (the core tools take GNU flags)",
            Userland::Bsd => "BSD (the core tools take BSD flags, not GNU ones)",
            Userland::BusyBox => "BusyBox (the core tools take a subset of the usual flags)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Manual,
    Help,
}

/// A program of the topic that is installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Documented {
    pub name: String,
    /// Where it is installed, with the home directory written as `~`:
    /// `/opt/homebrew/bin/tar` tells a model which `tar` this is, and the
    /// user's name is not for it to know.
    pub path: String,
    /// Where its documentation came from and the excerpt of it; `None` when
    /// the machine has none.
    pub docs: Option<(Source, String)>,
}

/// What scouting found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scouted {
    pub os: String,
    pub arch: String,
    pub shell: String,
    pub package_managers: Vec<&'static str>,
    pub userland: Option<Userland>,
    /// The program that runs the lesson's command lines.
    pub interpreter: String,
    pub commands: Vec<Documented>,
    /// Words of the topic that could name a program and are not on `PATH`.
    pub absent: Vec<String>,
    /// The topic is a single word, and so the name of a command.
    pub one_word: bool,
}

impl Scouted {
    /// The command the topic names, when it is not installed.
    pub fn not_installed(&self) -> Option<&str> {
        match self.absent.as_slice() {
            [name] if self.one_word => Some(name),
            _ => None,
        }
    }

    /// The parts of the line that tells the learner what the lesson is
    /// built from: `using local docs: man tar`, `macOS 26.3`, `zsh`, `brew`.
    pub fn headline(&self) -> Vec<String> {
        let sources: Vec<String> = self
            .commands
            .iter()
            .filter_map(|command| match command.docs {
                Some((Source::Manual, _)) => Some(format!("man {}", command.name)),
                Some((Source::Help, _)) => Some(format!("{} --help", command.name)),
                None => None,
            })
            .collect();
        let mut parts = Vec::new();
        parts.push(match self.not_installed() {
            _ if !sources.is_empty() => format!("using local docs: {}", sources.join(", ")),
            Some(name) => format!("{name} is not installed"),
            None => "no local docs for this topic".to_owned(),
        });
        parts.push(self.os.clone());
        if self.shell != UNKNOWN_SHELL {
            parts.push(self.shell.clone());
        }
        if !self.package_managers.is_empty() {
            parts.push(self.package_managers.join(", "));
        }
        parts
    }

    /// The facts about the machine, as every prompt of the lesson gets them
    /// and as the saved lesson keeps them. No host name, no user name, no
    /// directory.
    pub fn system_summary(&self) -> String {
        let mut lines = vec![
            format!("OS: {}", self.os),
            format!("Architecture: {}", self.arch),
            format!("The learner's shell: {}", self.shell),
        ];
        if !self.package_managers.is_empty() {
            lines.push(format!(
                "Package managers: {}",
                self.package_managers.join(", ")
            ));
        }
        if let Some(userland) = self.userland {
            lines.push(format!("Userland: {}", userland.describe()));
        }
        lines.push(format!("Practice lines are run by: {}", self.interpreter));
        lines.join("\n")
    }
}

/// The machine, as far as scouting asks it anything.
#[async_trait]
pub trait Host: Sync {
    /// Where the program `name` is on `PATH`.
    fn locate(&self, name: &str) -> Option<PathBuf>;
    /// The manual page of `name` as `man` prints it; `None` without one.
    async fn manual(&self, name: &str) -> Option<String>;
    /// What a `<name> --help` line prints.
    async fn help(&self, line: &Authorized) -> Option<String>;
    /// What `<program> --version` prints, whether or not the program knows
    /// the option.
    async fn version(&self, program: &str) -> Option<String>;
}

/// This machine.
pub struct LocalHost {
    /// Runs the `--help` lines: two seconds, no input, no hooks.
    runner: Runner,
    cancel: CancellationToken,
}

impl LocalHost {
    pub fn new(interpreter: Interpreter, cancel: CancellationToken) -> LocalHost {
        LocalHost {
            runner: Runner::new(interpreter).timeout(Some(PROBE_TIMEOUT)),
            cancel,
        }
    }
}

#[async_trait]
impl Host for LocalHost {
    fn locate(&self, name: &str) -> Option<PathBuf> {
        find_program(name)
    }

    async fn manual(&self, name: &str) -> Option<String> {
        let page = Program::new("man")
            .arg(name)
            // Whatever pager is configured, the page goes to the pipe.
            .env("MANPAGER", "cat")
            .env("PAGER", "cat")
            .env("MANWIDTH", "80")
            .stdin(Stdin::Null)
            .timeout(MANUAL_TIMEOUT)
            .max_output(MAX_MANUAL_BYTES)
            .cancel(self.cancel.clone())
            .output()
            .await
            .ok()?;
        (page.success() && !page.stdout.is_empty()).then(|| page.stdout_text())
    }

    async fn help(&self, line: &Authorized) -> Option<String> {
        let printed = self
            .runner
            .command(line)
            .cancel(self.cancel.clone())
            .output()
            .await
            .ok()?;
        (!printed.exit.timed_out).then_some(printed.output)
    }

    async fn version(&self, program: &str) -> Option<String> {
        let printed = Program::new(program)
            .arg("--version")
            .stdin(Stdin::Null)
            .merge_stderr()
            .timeout(PROBE_TIMEOUT)
            .max_output(64 * 1024)
            .cancel(self.cancel.clone())
            .output()
            .await
            .ok()?;
        Some(printed.stdout_text())
    }
}

/// Gathers what `host` knows about `topic`.
pub async fn scout(
    topic: &str,
    system: &SystemInfo,
    home: Option<&Path>,
    interpreter: &Interpreter,
    host: &dyn Host,
) -> Scouted {
    let words = command_words(topic);
    let (found, absent) = installed(&words, host);
    // The unattended probe is judged by the policy as it stands, whatever
    // the switch that relaxes it for commands the user watches.
    let policy = Policy::new(interpreter.dialect());
    let mut commands = Vec::new();
    for (name, path) in found {
        let docs = match host.manual(&name).await {
            Some(page) => Some((Source::Manual, manual_excerpt(&plain(&page)))),
            None => match help_line(&name, &policy) {
                Some(line) => host
                    .help(&line)
                    .await
                    .map(|printed| plain(&printed))
                    .filter(|printed| !printed.is_empty())
                    .map(|printed| (Source::Help, cut_to(&printed, MAX_DOC_CHARS))),
                None => None,
            },
        };
        let path = match home.and_then(|home| path.strip_prefix(home).ok()) {
            Some(under_home) => Path::new("~").join(under_home),
            None => path,
        };
        commands.push(Documented {
            name,
            path: one_line(&path.to_string_lossy()),
            docs,
        });
    }
    let userland = if cfg!(windows) {
        None
    } else {
        let probe = USERLAND_PROBES
            .iter()
            .find(|probe| !words.iter().any(|word| word.eq_ignore_ascii_case(probe)));
        let printed = match probe {
            Some(probe) => host.version(probe).await,
            None => None,
        };
        userland(printed.as_deref())
    };
    Scouted {
        os: one_line(&system.os),
        arch: one_line(&system.arch),
        shell: one_line(&system.shell),
        package_managers: system.package_managers.clone(),
        userland,
        interpreter: interpreter.name().to_owned(),
        commands,
        absent,
        one_word: topic.split_whitespace().count() == 1,
    }
}

/// The words of `topic` that could be the name of a program, in order,
/// each once: letters, digits and `. _ + -` after a letter or digit, with
/// the punctuation of the sentence around them taken off.
fn command_words(topic: &str) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    for word in topic.split_whitespace() {
        let word = word.trim_matches(|c: char| ",.;:!?\"'`()[]{}<>".contains(c));
        let named_like_a_program = word.len() <= 64
            && word.starts_with(|c: char| c.is_ascii_alphanumeric())
            && word
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c));
        if named_like_a_program && !words.iter().any(|known| known.eq_ignore_ascii_case(word)) {
            words.push(word.to_owned());
        }
    }
    words
}

/// The programs among `words` that are installed, at most [`MAX_COMMANDS`],
/// and the words that are not programs here.
fn installed(words: &[String], host: &dyn Host) -> (Vec<(String, PathBuf)>, Vec<String>) {
    let is_grammar = |word: &String| {
        words.len() > 1 && GRAMMAR_WORDS.contains(&word.to_ascii_lowercase().as_str())
    };
    // A capital at the start of a sentence does not make another program.
    let locate = |word: &String| {
        let lower = word.to_ascii_lowercase();
        host.locate(&lower)
            .map(|path| (lower, path))
            .or_else(|| host.locate(word).map(|path| (word.clone(), path)))
    };
    let mut found = Vec::new();
    let mut absent = Vec::new();
    for word in words.iter().filter(|word| !is_grammar(word)) {
        match locate(word) {
            Some(program) if found.len() < MAX_COMMANDS => found.push(program),
            Some(_) => {}
            None => absent.push(word.clone()),
        }
    }
    if found.is_empty() {
        found.extend(
            words
                .iter()
                .filter(|word| is_grammar(word))
                .filter_map(locate)
                .take(MAX_COMMANDS),
        );
    }
    (found, absent)
}

/// The `<name> --help` line, when it may be run unasked.
fn help_line(name: &str, policy: &Policy) -> Option<Authorized> {
    if NEVER_STARTED.contains(&name) {
        return None;
    }
    let verdict = policy.classify(&format!("{name} --help"));
    if !verdict.is_allowed() {
        return None;
    }
    verdict.authorize(Consent::None).ok()
}

/// What a core tool's `--version` printed, read as the userland: GNU's tool
/// names itself, BusyBox names itself while refusing the option, and the
/// BSD ones only complain about it. Without an answer, the system decides.
fn userland(version: Option<&str>) -> Option<Userland> {
    let printed = version.unwrap_or_default();
    // uutils is a rewrite of GNU coreutils that takes the same flags.
    if printed.contains("GNU") || printed.contains("uutils") {
        Some(Userland::Gnu)
    } else if printed.contains("BusyBox") {
        Some(Userland::BusyBox)
    } else if cfg!(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    )) {
        Some(Userland::Bsd)
    } else {
        None
    }
}

/// `text` as plain lines: `man` writes bold and underline to a pipe as
/// overstrikes (`x`, backspace, `x`) or as escape sequences, and neither
/// belongs in a prompt.
fn plain(text: &str) -> String {
    let mut kept = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{8}' => {
                kept.pop();
            }
            '\u{1b}' => match chars.next() {
                // A control sequence ends at its first letter or symbol.
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                // An operating-system command (a hyperlink) ends at a bell
                // or at the string terminator.
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' || (c == '\u{1b}' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\r' => {}
            c if c.is_control() && c != '\n' && c != '\t' => {}
            c => kept.push(c),
        }
    }
    let mut lines: Vec<&str> = Vec::new();
    for line in kept.lines().map(str::trim_end) {
        // One blank line separates; more say nothing.
        if !(line.is_empty() && lines.last().is_none_or(|last| last.is_empty())) {
            lines.push(line);
        }
    }
    lines.join("\n").trim_end().to_owned()
}

/// The parts of a manual page a lesson is written from: name, synopsis,
/// the head of the description and the options, within
/// [`MAX_DOC_CHARS`]. A page whose sections cannot be told apart (headings
/// in another language) is cut after its start.
fn manual_excerpt(page: &str) -> String {
    let section = |title: &str| sections(page).find(|(heading, _)| *heading == title);
    let (name, synopsis, description, options) = (
        section("NAME"),
        section("SYNOPSIS"),
        section("DESCRIPTION"),
        section("OPTIONS"),
    );
    if name.is_none() && synopsis.is_none() && description.is_none() {
        return cut_to(page, MAX_DOC_CHARS);
    }
    // BSD pages list the options inside the description: without a section
    // of their own, the description gets the room of both.
    let description_chars = if options.is_some() {
        DESCRIPTION_HEAD_CHARS
    } else {
        MAX_DOC_CHARS
    };
    let mut excerpt = String::new();
    for (part, limit) in [
        (name, NAME_CHARS),
        (synopsis, SYNOPSIS_CHARS),
        (description, description_chars),
        (options, MAX_DOC_CHARS),
    ] {
        let Some((heading, body)) = part else {
            continue;
        };
        let lead = if excerpt.is_empty() { "" } else { "\n\n" };
        let titled = format!("{lead}{heading}\n");
        let room = MAX_DOC_CHARS.saturating_sub(excerpt.chars().count() + titled.chars().count());
        // A section that would be all but cut away says nothing.
        if room < 200 {
            break;
        }
        excerpt.push_str(&titled);
        excerpt.push_str(&cut_to(body, limit.min(room)));
    }
    excerpt
}

/// The sections of a manual page: each heading with the text under it. A
/// heading stands at the left margin and has no lower-case letter.
fn sections(page: &str) -> impl Iterator<Item = (&str, &str)> {
    let is_heading = |line: &str| {
        line.starts_with(|c: char| c.is_alphabetic())
            && !line.chars().any(char::is_lowercase)
            && line.len() < 40
    };
    let mut starts: Vec<(usize, &str)> = Vec::new();
    let mut offset = 0;
    for line in page.split_inclusive('\n') {
        let heading = line.trim_end();
        if is_heading(heading) {
            starts.push((offset, heading));
        }
        offset += line.len();
    }
    let ends: Vec<usize> = starts
        .iter()
        .skip(1)
        .map(|(start, _)| *start)
        .chain([page.len()])
        .collect();
    starts
        .into_iter()
        .zip(ends)
        .map(move |((start, heading), end)| {
            (heading, page[start + heading.len()..end].trim_matches('\n'))
        })
}

/// The first `limit` characters of `text`, less the room for the mark that
/// says it was cut; all of it when it fits.
fn cut_to(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let kept = fsutil::head(text, limit.saturating_sub(CUT.len() + 1));
    format!("{}\n{CUT}", kept.trim_end())
}
