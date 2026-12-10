//! `execute_code`: run a snippet the model wrote.
//!
//! The user is shown the source, not the name of a temporary file as in
//! 3.x. A shell script is read by the local policy first, so what the
//! policy denies as a command is denied as a script too, in every mode.
//! The snippet runs through the same runner as a command line: time limit,
//! output cap, process-tree kill, command hooks.

use std::io::Write;
use std::path::{Path, PathBuf};

use gpterminal_exec::{Consent, Dialect, find_program};
use serde::Deserialize;
use serde_json::Value;
use tempfile::TempPath;

use super::command::run_failure;
use super::{Call, Flow, Reply, Tools, blocking, parse};
use crate::approval::{Action, ApprovalRequest, CodeRequest};

const PLAN_NOTICE: &str =
    "Code not executed: plan mode is read-only. It will run after the plan is approved.";

#[derive(Deserialize)]
struct CodeArgs {
    language: String,
    code: String,
}

/// A language `execute_code` accepts.
#[derive(Debug)]
pub(super) struct Language {
    /// The name results and tool descriptions use.
    name: &'static str,
    /// What a model may call it. 3.x took these, and saved sessions hold
    /// them.
    aliases: &'static [&'static str],
    extension: &'static str,
    /// The programs that run it, in the order they are looked for.
    programs: &'static [&'static str],
    /// What goes between the program and the source file.
    arguments: &'static [&'static str],
    /// The source is a script for a POSIX shell, which the policy can read.
    shell: bool,
}

/// On Windows `python3` is, where Python is not installed, an alias that
/// opens the store: the names that are real come first.
const PYTHON: &[&str] = if cfg!(windows) {
    &["python", "py", "python3"]
} else {
    &["python3", "python"]
};

/// A system without bash (Alpine, BusyBox) still has `sh`.
const SHELL: &[&str] = if cfg!(windows) {
    &["bash"]
} else {
    &["bash", "sh"]
};

const LANGUAGES: [Language; 5] = [
    Language {
        name: "python",
        aliases: &["python", "python3"],
        extension: ".py",
        programs: PYTHON,
        arguments: &[],
        shell: false,
    },
    Language {
        name: "javascript",
        aliases: &["javascript", "js", "node"],
        extension: ".js",
        programs: &["node"],
        arguments: &[],
        shell: false,
    },
    Language {
        name: "bash",
        aliases: &["bash", "sh"],
        extension: ".sh",
        programs: SHELL,
        arguments: &[],
        shell: true,
    },
    Language {
        name: "ruby",
        aliases: &["ruby"],
        extension: ".rb",
        programs: &["ruby"],
        arguments: &[],
        shell: false,
    },
    Language {
        name: "go",
        aliases: &["go"],
        extension: ".go",
        programs: &["go"],
        arguments: &["run"],
        shell: false,
    },
];

/// The languages that have an interpreter on this machine.
#[derive(Debug)]
pub(super) struct Interpreters(Vec<(&'static Language, PathBuf)>);

impl Interpreters {
    pub(super) fn detect() -> Interpreters {
        Interpreters::found_by(&|program| find_program(program))
    }

    fn found_by(find: &dyn Fn(&str) -> Option<PathBuf>) -> Interpreters {
        Interpreters(
            LANGUAGES
                .iter()
                .filter_map(|language| {
                    let program = language.programs.iter().find_map(|program| find(program))?;
                    Some((language, program))
                })
                .collect(),
        )
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn names(&self) -> Vec<&'static str> {
        self.0.iter().map(|(language, _)| language.name).collect()
    }

    /// The language a model named and the program that runs it.
    fn named(&self, written: &str) -> Result<(&'static Language, &Path), String> {
        let wanted = written.trim().to_lowercase();
        let Some(language) = LANGUAGES
            .iter()
            .find(|language| language.aliases.contains(&wanted.as_str()))
        else {
            return Err(format!(
                "unsupported language {written:?}; supported: {}",
                self.names().join(", ")
            ));
        };
        self.0
            .iter()
            .find(|(installed, _)| installed.name == language.name)
            .map(|(_, program)| (language, program.as_path()))
            .ok_or_else(|| {
                format!(
                    "no interpreter for {} is installed (looked for {})",
                    language.name,
                    language.programs.join(", ")
                )
            })
    }
}

impl Tools {
    pub(super) async fn execute_code(&self, arguments: Value, call: &mut Call<'_>) -> Flow {
        self.require_writable("execute_code")?;
        let args: CodeArgs = parse(arguments)?;
        let (language, program) = self
            .interpreters
            .named(&args.language)
            .map_err(Reply::error)?;
        if args.code.trim().is_empty() {
            return Err(Reply::error("code cannot be empty"));
        }
        let policy = language
            .shell
            .then(|| self.script_policy.classify(&args.code));
        if let Some(Err(denied)) = policy
            .as_ref()
            .map(|verdict| verdict.authorize(Consent::Flag))
        {
            return Err(Reply::denied(format!("Error: {denied}")));
        }
        let consent = self
            .permit(
                call,
                Action::ExecuteCode,
                PLAN_NOTICE,
                "Code execution rejected by user.",
                || {
                    ApprovalRequest::Code(CodeRequest {
                        language: language.name.to_owned(),
                        source: args.code.clone(),
                        program: program.to_path_buf(),
                        policy: policy.clone(),
                    })
                },
            )
            .await?;

        let source = {
            let code = args.code;
            blocking(move || source_file(language.extension, &code))
                .await?
                .map_err(Reply::error)?
        };
        let line = invocation(
            self.interpreter().dialect(),
            program,
            language.arguments,
            &source,
        )
        .map_err(Reply::error)?;
        // The line is this program's own, but it runs the model's code: it
        // takes the road every model-issued command takes.
        let authorized = self
            .policy
            .classify(&line)
            .authorize(consent)
            .map_err(Reply::error)?;
        let cwd = self.cwd();
        let (run, mut live) = self.live_run(&authorized, &cwd, call);
        // 3.x headed the result with the name it was given, and saved
        // sessions hold `[python3]`, `[js]` and `[sh]`.
        let heading = format!("[{}]", args.language.trim().to_lowercase());
        match live.forward_during(run.output(), call).await {
            Ok(finished) => {
                let code = finished.exit.shell_code();
                Ok(Reply::ok(format!(
                    "{heading}\nExit code: {code}\nOutput:\n{}",
                    self.output_text(&finished)
                ))
                .with_exit_code(code))
            }
            Err(error) => Err(run_failure("execute code", &heading, error)),
        }
    }
}

/// The source in a file of its own, readable by the user alone and removed
/// when the returned path is dropped.
fn source_file(extension: &str, code: &str) -> Result<TempPath, String> {
    let mut file = tempfile::Builder::new()
        .prefix("gpterminal-code-")
        .suffix(extension)
        .tempfile()
        .map_err(|error| format!("create temp file: {error}"))?;
    file.write_all(code.as_bytes())
        .and_then(|()| file.flush())
        .map_err(|error| format!("write temp file: {error}"))?;
    // Closed before the interpreter opens it: Windows would not let both
    // hold the file.
    Ok(file.into_temp_path())
}

/// The command line that has `program` run `source`, in the grammar of the
/// interpreter that will read the line.
fn invocation(
    dialect: Dialect,
    program: &Path,
    arguments: &[&str],
    source: &Path,
) -> Result<String, String> {
    let words = [program.to_str()]
        .into_iter()
        .chain(arguments.iter().copied().map(Some))
        .chain([source.to_str()]);
    let mut line = match dialect {
        // The call operator: a quoted string alone is a value to PowerShell,
        // not a command.
        Dialect::PowerShell => String::from("&"),
        Dialect::Posix | Dialect::Cmd => String::new(),
    };
    for word in words {
        let quoted = word.and_then(|word| quoted(dialect, word)).ok_or_else(|| {
            format!(
                "execute code: the path {} or {} cannot be written safely in a {dialect} \
                 command line",
                program.display(),
                source.display()
            )
        })?;
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(&quoted);
    }
    Ok(line)
}

/// `text` as one literal word, or `None` when the grammar has no way to
/// write it as one.
fn quoted(dialect: Dialect, text: &str) -> Option<String> {
    match dialect {
        Dialect::Posix => Some(format!("'{}'", text.replace('\'', "'\\''"))),
        // PowerShell takes the typographic quotes for quotes as well.
        Dialect::PowerShell => (!text.contains(['\u{2018}', '\u{2019}', '\u{201a}', '\u{201b}']))
            .then(|| format!("'{}'", text.replace('\'', "''"))),
        // cmd expands `%NAME%` inside quotes and cannot quote a quote.
        Dialect::Cmd => (!text.contains(|c: char| c == '"' || c == '%' || c.is_control()))
            .then(|| format!("\"{text}\"")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn installed(programs: &'static [&'static str]) -> Interpreters {
        Interpreters::found_by(&|program| {
            programs
                .contains(&program)
                .then(|| Path::new("/opt/bin").join(program))
        })
    }

    #[test]
    fn only_languages_with_an_interpreter_are_offered() {
        let found = installed(&["node", "go"]);
        assert_eq!(found.names(), ["javascript", "go"]);
        assert!(installed(&[]).is_empty());
    }

    #[test]
    fn a_language_is_known_by_the_names_3x_took() {
        let found = installed(&["python3", "node", "bash", "ruby", "go"]);
        for (written, name) in [
            ("python", "python"),
            ("Python3", "python"),
            (" js ", "javascript"),
            ("node", "javascript"),
            ("sh", "bash"),
            ("ruby", "ruby"),
            ("go", "go"),
        ] {
            assert_eq!(found.named(written).unwrap().0.name, name, "{written}");
        }
        assert_eq!(
            found.named("cobol").unwrap_err(),
            "unsupported language \"cobol\"; supported: python, javascript, bash, ruby, go"
        );
    }

    #[test]
    fn a_language_without_its_interpreter_says_what_was_looked_for() {
        let error = installed(&["node"]).named("ruby").unwrap_err();
        assert_eq!(
            error,
            "no interpreter for ruby is installed (looked for ruby)"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn the_first_program_found_runs_the_language() {
        let fallback = installed(&["python", "sh"]);
        assert_eq!(
            fallback.named("python").unwrap().1,
            Path::new("/opt/bin/python")
        );
        assert_eq!(fallback.named("bash").unwrap().1, Path::new("/opt/bin/sh"));
        let preferred = installed(&["python", "python3"]);
        assert_eq!(
            preferred.named("python").unwrap().1,
            Path::new("/opt/bin/python3")
        );
    }

    #[test]
    fn the_command_line_quotes_every_word_for_its_grammar() {
        let line = |dialect, program: &str, source: &str| {
            invocation(dialect, Path::new(program), &["run"], Path::new(source))
        };
        assert_eq!(
            line(Dialect::Posix, "/usr/bin/go", "/tmp/it's here/x.go").unwrap(),
            "'/usr/bin/go' 'run' '/tmp/it'\\''s here/x.go'"
        );
        assert_eq!(
            line(
                Dialect::PowerShell,
                "C:\\Go\\go.exe",
                "C:\\Users\\O'Neil\\x.go"
            )
            .unwrap(),
            "& 'C:\\Go\\go.exe' 'run' 'C:\\Users\\O''Neil\\x.go'"
        );
        assert_eq!(
            line(
                Dialect::Cmd,
                "C:\\Program Files\\Go\\go.exe",
                "C:\\Temp\\x.go"
            )
            .unwrap(),
            "\"C:\\Program Files\\Go\\go.exe\" \"run\" \"C:\\Temp\\x.go\""
        );
    }

    #[test]
    fn a_path_the_grammar_cannot_quote_is_refused() {
        assert!(
            invocation(
                Dialect::Cmd,
                Path::new("go"),
                &[],
                Path::new("C:\\100%\\x.go")
            )
            .is_err()
        );
        assert!(
            invocation(
                Dialect::PowerShell,
                Path::new("go"),
                &[],
                Path::new("C:\\it\u{2019}s\\x.go")
            )
            .is_err()
        );
    }

    #[test]
    fn the_source_file_holds_the_code_and_goes_away() {
        let source = source_file(".py", "print('hi')\n").unwrap();
        let path = source.to_path_buf();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "print('hi')\n");
        assert_eq!(path.extension().unwrap(), "py");
        drop(source);
        assert!(!path.exists());
    }
}
