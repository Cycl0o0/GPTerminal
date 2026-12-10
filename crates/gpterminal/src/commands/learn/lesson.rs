//! A lesson: its shape, how a model's reply becomes one, and how an
//! exercise's check is decided.
//!
//! The reply is read leniently where that takes no guessing: prose or a code
//! fence around the JSON, an optional member left out, a number or a switch
//! given as text. What it says is checked strictly: every text has a length
//! limit, a check names a type the runtime knows, a path stays inside the
//! practice directory. A step that breaks a rule is left out, and a lesson
//! with no step left is refused.
//!
//! A check never trusts the lesson either. The paths it reads are resolved
//! against the practice directory again when it runs, links followed, so a
//! link the learner or a setup line made cannot lead it elsewhere.
//!
//! Nor do the command lines a lesson runs for an exercise, its setup and
//! its `command` check: the policy reads each before it is offered, see
//! [`Exercise::vet`].

use std::fs::File;
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};

use gpterminal_ai::json::{self, ExtractError};
use gpterminal_exec::{Policy, Verdict, Workspace};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[cfg(test)]
mod tests;

/// A lesson is a few thousand characters. A reply far beyond that is not
/// one, and is not parsed.
const MAX_REPLY_BYTES: usize = 256 * 1024;
pub const MAX_STEPS: usize = 12;
const MAX_TITLE_CHARS: usize = 120;
const MAX_SUMMARY_CHARS: usize = 600;
/// The prompt asks for about 120 words; this leaves room for a language
/// with long words and for a code block.
const MAX_EXPLAIN_CHARS: usize = 3_000;
const MAX_RECAP_CHARS: usize = 6_000;
/// A command line, a task, or the line under an example.
const MAX_LINE_CHARS: usize = 1_000;
const MAX_PATH_CHARS: usize = 300;
const MAX_SETUP_LINES: usize = 20;
const MAX_HINTS: usize = 6;
/// How much of a file a `file_contains` check reads.
const MAX_CHECKED_FILE_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lesson {
    pub title: String,
    pub summary: String,
    pub steps: Vec<Step>,
    /// A markdown cheat sheet of what was covered; may be empty.
    pub recap: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    pub title: String,
    /// Markdown.
    pub explain: String,
    pub example: Option<Example>,
    /// `None` for a step that only explains.
    pub exercise: Option<Exercise>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Example {
    pub command: String,
    pub explain: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Exercise {
    pub task: String,
    /// Command lines that build what the exercise needs in an empty
    /// directory.
    pub setup: Vec<String>,
    pub check: Check,
    pub hints: Vec<String>,
    pub solution: String,
    /// The learner's command needs the terminal itself (an editor, a
    /// pager): it runs with the terminal and its output is not captured.
    pub interactive: bool,
}

/// How an attempt is judged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Check {
    /// The learner's command ended with this status.
    ExitCode {
        code: i32,
    },
    /// The learner's command printed this text.
    OutputContains {
        text: String,
    },
    /// This path, relative to the practice directory, exists afterwards.
    FileExists {
        path: String,
    },
    FileContains {
        path: String,
        text: String,
    },
    /// This command line ends with status 0 afterwards.
    Command {
        run: String,
    },
    /// Nothing local can tell: the model is shown the attempt.
    Judge,
}

/// A lesson read from a reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parsed {
    pub lesson: Lesson,
    /// How many of the steps the reply holds are not in the lesson: those
    /// that break a rule, and those past the last one a lesson may have.
    pub steps_left_out: usize,
}

/// The lesson `reply` holds, or what is wrong with the reply: a clause that
/// can follow "That reply could not be used:".
pub fn parse(reply: &str) -> Result<Parsed, String> {
    if reply.len() > MAX_REPLY_BYTES {
        return Err(format!(
            "it is longer than {} KB, far more than a lesson takes",
            MAX_REPLY_BYTES / 1024
        ));
    }
    let value: Value = json::extract(reply).map_err(|problem| match problem {
        ExtractError::NotFound => "it holds no JSON object".to_owned(),
        ExtractError::Invalid(error) => format!("its JSON cannot be read: {error}"),
    })?;
    let fields = object(&value, "the reply")?;
    let title = required(fields, "title", MAX_TITLE_CHARS)?;
    let summary = text(fields, "summary", MAX_SUMMARY_CHARS)?.unwrap_or_default();
    let recap = text(fields, "recap", MAX_RECAP_CHARS)?.unwrap_or_default();
    let written = match fields.get("steps") {
        Some(Value::Array(steps)) if !steps.is_empty() => steps,
        _ => return Err("it has no `steps`".to_owned()),
    };

    let mut steps = Vec::new();
    let mut problems = Vec::new();
    for (index, step) in written.iter().enumerate() {
        if steps.len() == MAX_STEPS {
            break;
        }
        match read_step(step) {
            Ok(step) => steps.push(step),
            Err(problem) => problems.push(format!("step {}: {problem}", index + 1)),
        }
    }
    if steps.is_empty() {
        return Err(format!(
            "none of its steps can be used ({})",
            problems.join("; ")
        ));
    }
    Ok(Parsed {
        steps_left_out: written.len() - steps.len(),
        lesson: Lesson {
            title,
            summary,
            steps,
            recap,
        },
    })
}

type Fields = Map<String, Value>;

fn object<'v>(value: &'v Value, what: &str) -> Result<&'v Fields, String> {
    value
        .as_object()
        .ok_or_else(|| format!("{what} is not a JSON object"))
}

/// The text of member `name`; `None` when it is absent, null or empty.
fn text(fields: &Fields, name: &str, limit: usize) -> Result<Option<String>, String> {
    match fields.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(written)) => clean(written, name, limit),
        Some(_) => Err(format!("`{name}` is not text")),
    }
}

/// `written` without the space around it, when it is within `limit` and
/// holds no control character: a line that is run or shown must be what it
/// looks like. `None` when nothing is left.
fn clean(written: &str, name: &str, limit: usize) -> Result<Option<String>, String> {
    let written = written.replace("\r\n", "\n");
    let written = written.trim();
    if written.chars().count() > limit {
        return Err(format!("`{name}` is longer than {limit} characters"));
    }
    if written
        .chars()
        .any(|c| c.is_control() && c != '\n' && c != '\t')
    {
        return Err(format!("`{name}` holds a control character"));
    }
    Ok((!written.is_empty()).then(|| written.to_owned()))
}

fn required(fields: &Fields, name: &str, limit: usize) -> Result<String, String> {
    text(fields, name, limit)?.ok_or_else(|| format!("`{name}` is missing"))
}

fn read_step(value: &Value) -> Result<Step, String> {
    let fields = object(value, "it")?;
    Ok(Step {
        title: required(fields, "title", MAX_TITLE_CHARS)?,
        explain: required(fields, "explain", MAX_EXPLAIN_CHARS)?,
        example: read_example(fields.get("example"))?,
        exercise: read_exercise(fields.get("exercise"))?,
    })
}

fn read_example(value: Option<&Value>) -> Result<Option<Example>, String> {
    let fields = match value {
        None | Some(Value::Null) => return Ok(None),
        Some(value) => object(value, "`example`")?,
    };
    let Some(command) = text(fields, "command", MAX_LINE_CHARS)? else {
        return Ok(None);
    };
    Ok(Some(Example {
        command,
        explain: text(fields, "explain", MAX_LINE_CHARS)?.unwrap_or_default(),
    }))
}

fn read_exercise(value: Option<&Value>) -> Result<Option<Exercise>, String> {
    let fields = match value {
        None | Some(Value::Null) => return Ok(None),
        Some(value) => object(value, "`exercise`")?,
    };
    let interactive = match fields.get("interactive") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(interactive)) => *interactive,
        Some(Value::String(word)) if word.eq_ignore_ascii_case("true") => true,
        Some(Value::String(word)) if word.eq_ignore_ascii_case("false") => false,
        Some(_) => return Err("`interactive` is neither true nor false".to_owned()),
    };
    let setup = lines(fields, "setup")?;
    if setup.len() > MAX_SETUP_LINES {
        return Err(format!("`setup` has more than {MAX_SETUP_LINES} lines"));
    }
    let mut hints = lines(fields, "hints")?;
    hints.truncate(MAX_HINTS);
    let check = match fields.get("check") {
        None | Some(Value::Null) => return Err("`check` is missing".to_owned()),
        Some(value) => read_check(object(value, "`check`")?)?,
    };
    if interactive && matches!(check, Check::OutputContains { .. }) {
        return Err(
            "an interactive exercise has no captured output for `output_contains` to read"
                .to_owned(),
        );
    }
    Ok(Some(Exercise {
        task: required(fields, "task", MAX_LINE_CHARS)?,
        setup,
        check,
        hints,
        solution: required(fields, "solution", MAX_LINE_CHARS)?,
        interactive,
    }))
}

/// A list of lines; a single line is taken as a list of one.
fn lines(fields: &Fields, name: &str) -> Result<Vec<String>, String> {
    let written = match fields.get(name) {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(written)) => written.as_slice(),
        Some(line @ Value::String(_)) => std::slice::from_ref(line),
        Some(_) => return Err(format!("`{name}` is not a list")),
    };
    let mut lines = Vec::new();
    for (index, line) in written.iter().enumerate() {
        let entry = format!("{name}[{index}]");
        let Value::String(line) = line else {
            return Err(format!("`{entry}` is not text"));
        };
        lines.extend(clean(line, &entry, MAX_LINE_CHARS)?);
    }
    Ok(lines)
}

fn read_check(fields: &Fields) -> Result<Check, String> {
    let kind = required(fields, "type", MAX_TITLE_CHARS).map_err(|problem| in_check(&problem))?;
    let member = |name: &str, limit: usize| {
        required(fields, name, limit).map_err(|problem| in_check(&problem))
    };
    match kind.as_str() {
        "exit_code" => {
            let code = match fields.get("code") {
                Some(Value::Number(code)) => code.as_i64(),
                Some(Value::String(code)) => code.trim().parse().ok(),
                _ => None,
            };
            match code.and_then(|code| u8::try_from(code).ok()) {
                Some(code) => Ok(Check::ExitCode {
                    code: i32::from(code),
                }),
                None => Err("`check.code` is not an exit status from 0 to 255".to_owned()),
            }
        }
        "output_contains" => Ok(Check::OutputContains {
            text: member("text", MAX_LINE_CHARS)?,
        }),
        "file_exists" => Ok(Check::FileExists {
            path: checked_path(&member("path", MAX_PATH_CHARS)?)?,
        }),
        "file_contains" => Ok(Check::FileContains {
            path: checked_path(&member("path", MAX_PATH_CHARS)?)?,
            text: member("text", MAX_LINE_CHARS)?,
        }),
        "command" => Ok(Check::Command {
            run: member("run", MAX_LINE_CHARS)?,
        }),
        "judge" => Ok(Check::Judge),
        other => Err(format!(
            "`check.type` is `{other}`, which is not a check type"
        )),
    }
}

/// `problem` names a member of the check by its bare name.
fn in_check(problem: &str) -> String {
    problem.replacen('`', "`check.", 1)
}

fn checked_path(path: &str) -> Result<String, String> {
    if stays_inside(path) {
        Ok(path.to_owned())
    } else {
        Err(format!(
            "`check.path` is `{path}`, which leaves the practice directory"
        ))
    }
}

/// Whether `path`, as written, names something under the directory it is
/// taken from: relative, and never stepping up. A leading `~` is refused
/// too, since whoever wrote it meant a home directory.
fn stays_inside(path: &str) -> bool {
    !path.starts_with('~')
        && Path::new(path)
            .components()
            .all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
}

/// The command lines a lesson runs for an exercise, as the policy reads
/// them.
#[derive(Debug, Clone)]
pub struct Vetted {
    pub setup: Vec<Verdict>,
    /// The line of a `command` check.
    pub check: Option<Verdict>,
}

impl Vetted {
    /// Whether the policy found that every line only reads, so that they
    /// may run without the learner's say.
    pub fn reads_only(&self) -> bool {
        self.setup
            .iter()
            .chain(&self.check)
            .all(Verdict::is_read_only)
    }
}

impl Exercise {
    /// Reads the setup lines and the check command with `policy`. Fails
    /// with the reason the exercise cannot be offered: a line the policy
    /// blocks, or one that names a path outside the directory it runs in.
    /// What is left can still do more than read; see
    /// [`Vetted::reads_only`].
    pub fn vet(&self, policy: &Policy) -> Result<Vetted, String> {
        let vetted = Vetted {
            setup: self
                .setup
                .iter()
                .map(|line| policy.classify(line))
                .collect(),
            check: match &self.check {
                Check::Command { run } => Some(policy.classify(run)),
                _ => None,
            },
        };
        let lines = (vetted.setup.iter().map(|verdict| ("setup", verdict)))
            .chain(vetted.check.iter().map(|verdict| ("check", verdict)));
        for (part, verdict) in lines {
            if verdict.is_denied() {
                return Err(format!(
                    "its {part} needs a command the safety policy blocks: `{}`",
                    verdict.command()
                ));
            }
            if let Some(path) = verdict.outside_paths().first() {
                return Err(format!(
                    "its {part} reaches outside the practice directory: `{path}`"
                ));
            }
        }
        Ok(vetted)
    }
}

/// What one line the learner ran left behind.
#[derive(Debug, Clone, Copy)]
pub struct Attempt<'a> {
    pub exit_code: i32,
    /// What the line printed; empty for an interactive exercise.
    pub output: &'a str,
}

/// What a check says about an attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Settled {
    Passed,
    Failed,
    /// The check cannot be made; the text says why.
    Unverifiable(String),
}

impl Check {
    /// Decides the checks that need neither a process nor a model;
    /// `None` for a `command` check, which the caller runs, and for
    /// `judge`. `practice` is the step's directory.
    pub fn settle(&self, attempt: &Attempt<'_>, practice: &Workspace) -> Option<Settled> {
        let passed_if = |passed: bool| {
            Some(if passed {
                Settled::Passed
            } else {
                Settled::Failed
            })
        };
        match self {
            Check::ExitCode { code } => passed_if(attempt.exit_code == *code),
            Check::OutputContains { text } => passed_if(attempt.output.contains(text.as_str())),
            Check::FileExists { path } => match inside(practice, path) {
                Ok(file) => passed_if(file.exists()),
                Err(problem) => Some(Settled::Unverifiable(problem)),
            },
            Check::FileContains { path, text } => match inside(practice, path) {
                Ok(file) => passed_if(start_of(&file).is_some_and(|held| held.contains(text))),
                Err(problem) => Some(Settled::Unverifiable(problem)),
            },
            Check::Command { .. } | Check::Judge => None,
        }
    }

    /// The check in words, for the model that explains a failed attempt.
    pub fn describe(&self) -> String {
        match self {
            Check::ExitCode { code } => format!("the command must end with exit status {code}"),
            Check::OutputContains { text } => format!("the command must print `{text}`"),
            Check::FileExists { path } => format!("`{path}` must exist afterwards"),
            Check::FileContains { path, text } => {
                format!("the file `{path}` must contain `{text}` afterwards")
            }
            Check::Command { run } => format!("`{run}` must succeed afterwards"),
            Check::Judge => "a reviewer decides whether the task was done".to_owned(),
        }
    }
}

/// Where `path` leads inside the practice directory, links followed.
fn inside(practice: &Workspace, path: &str) -> Result<PathBuf, String> {
    let leaves = || format!("its path `{path}` leads outside the practice directory");
    if !stays_inside(path) {
        return Err(leaves());
    }
    practice.resolve(Path::new(""), path).map_err(|_| leaves())
}

/// The first megabyte of a file as text; `None` when it cannot be read.
fn start_of(file: &Path) -> Option<String> {
    let mut held = Vec::new();
    File::open(file)
        .ok()?
        .take(MAX_CHECKED_FILE_BYTES)
        .read_to_end(&mut held)
        .ok()?;
    Some(String::from_utf8_lossy(&held).into_owned())
}

impl Lesson {
    /// The lesson as one markdown document: what `--no-practice` prints.
    pub fn document(&self) -> String {
        let mut document = format!("# {}\n", self.title);
        if !self.summary.is_empty() {
            document.push_str(&format!("\n{}\n", self.summary));
        }
        for (index, step) in self.steps.iter().enumerate() {
            document.push_str(&format!(
                "\n## {}. {}\n\n{}\n",
                index + 1,
                step.title,
                step.explain
            ));
            if let Some(example) = &step.example {
                document.push_str(&format!("\n{}", code_block(&example.command)));
                if !example.explain.is_empty() {
                    document.push_str(&format!("\n{}\n", example.explain));
                }
            }
            if let Some(exercise) = &step.exercise {
                document.push_str(&format!(
                    "\n**Try it:** {}\n\n**Solution:**\n\n{}",
                    exercise.task,
                    code_block(&exercise.solution)
                ));
            }
        }
        if !self.recap.is_empty() {
            document.push_str(&format!("\n## Recap\n\n{}\n", self.recap));
        }
        document
    }
}

/// `command` in a fence longer than any run of backticks it holds.
fn code_block(command: &str) -> String {
    let longest_run = command.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest_run.max(2) + 1);
    format!("{fence}sh\n{command}\n{fence}\n")
}
