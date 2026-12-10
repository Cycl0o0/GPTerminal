//! Commands from the user's own configuration that run around the commands
//! and tool calls a model issues.
//!
//! A hook is the user's own line, so it is not classified by the policy. It
//! cannot block what it runs around: a hook that fails, takes too long or
//! cannot start is reported to the caller and the command goes ahead.
//! Nothing a hook prints reaches the terminal from here; it comes back in
//! the report for the caller to show.

use std::fmt;
use std::path::Path;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::decision::Authorized;
use crate::process::{ProcessError, Stdin};
use crate::runner::Interpreter;

/// How long one hook may run.
pub const HOOK_TIMEOUT: Duration = Duration::from_secs(30);

/// How much of a hook's output is kept, in bytes.
const HOOK_OUTPUT_LIMIT: usize = 64 * 1024;

/// When a hook runs. The names are the keys of `hooks` in `config.yaml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HookEvent {
    PreCommand,
    PostCommand,
    PreTool,
    PostTool,
}

impl HookEvent {
    pub const ALL: [HookEvent; 4] = [
        HookEvent::PreCommand,
        HookEvent::PostCommand,
        HookEvent::PreTool,
        HookEvent::PostTool,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            HookEvent::PreCommand => "pre_command",
            HookEvent::PostCommand => "post_command",
            HookEvent::PreTool => "pre_tool",
            HookEvent::PostTool => "post_tool",
        }
    }

    /// Letter case is ignored: 3.x lower-cased every key of the file.
    pub fn parse(name: &str) -> Option<HookEvent> {
        HookEvent::ALL
            .into_iter()
            .find(|event| event.as_str().eq_ignore_ascii_case(name))
    }
}

impl fmt::Display for HookEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The configured shell command lines, per event, in file order.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Hooks {
    pub pre_command: Vec<String>,
    pub post_command: Vec<String>,
    pub pre_tool: Vec<String>,
    pub post_tool: Vec<String>,
}

impl Hooks {
    pub fn commands(&self, event: HookEvent) -> &[String] {
        match event {
            HookEvent::PreCommand => &self.pre_command,
            HookEvent::PostCommand => &self.post_command,
            HookEvent::PreTool => &self.pre_tool,
            HookEvent::PostTool => &self.post_tool,
        }
    }

    pub fn commands_mut(&mut self, event: HookEvent) -> &mut Vec<String> {
        match event {
            HookEvent::PreCommand => &mut self.pre_command,
            HookEvent::PostCommand => &mut self.post_command,
            HookEvent::PreTool => &mut self.pre_tool,
            HookEvent::PostTool => &mut self.post_tool,
        }
    }

    /// Runs every command configured for `event`, one after the other, and
    /// hands a report for each to `report`.
    ///
    /// Each hook runs under `interpreter` in the working directory of the
    /// command it surrounds, for at most [`HOOK_TIMEOUT`], with what it is
    /// told in its environment: `GPT_EVENT`, and where they apply
    /// `GPT_COMMAND`, `GPT_WORK_DIR`, `GPT_TOOL`, `GPT_EXIT_CODE` and
    /// `GPT_DURATION_MS`. The output of the command, when there is one, is
    /// on the hook's standard input. Cancelling `cancel` stops the hook
    /// that is running and skips the rest.
    pub async fn fire(
        &self,
        event: HookEvent,
        context: &HookContext<'_>,
        interpreter: &Interpreter,
        cancel: &CancellationToken,
        report: impl FnMut(&HookReport),
    ) {
        self.fire_within(HOOK_TIMEOUT, event, context, interpreter, cancel, report)
            .await;
    }

    async fn fire_within(
        &self,
        limit: Duration,
        event: HookEvent,
        context: &HookContext<'_>,
        interpreter: &Interpreter,
        cancel: &CancellationToken,
        mut report: impl FnMut(&HookReport),
    ) {
        for (position, line) in self.commands(event).iter().enumerate() {
            let hook = Authorized::user_issued(line);
            let mut program = interpreter
                .invoke(&hook, false)
                .env("GPT_EVENT", event.as_str())
                .stdin(match context.output {
                    Some(output) => Stdin::Bytes(output.as_bytes().to_vec()),
                    None => Stdin::Null,
                })
                .merge_stderr()
                .max_output(HOOK_OUTPUT_LIMIT)
                .timeout(limit)
                .cancel(cancel.clone());
            // 3.3 always told a hook where the command runs: without a
            // directory of its own that is where this process is.
            match (context.work_dir, std::env::current_dir()) {
                (Some(dir), _) => program = program.current_dir(dir).env("GPT_WORK_DIR", dir),
                (None, Ok(dir)) => program = program.env("GPT_WORK_DIR", dir),
                (None, Err(_)) => {}
            }
            if let Some(command) = context.command {
                program = program.env("GPT_COMMAND", command);
            }
            if let Some(tool) = context.tool {
                program = program.env("GPT_TOOL", tool);
            }
            if let Some(code) = context.exit_code {
                program = program.env("GPT_EXIT_CODE", code.to_string());
            }
            if let Some(duration) = context.duration {
                program = program.env("GPT_DURATION_MS", duration.as_millis().to_string());
            }

            let (outcome, output) = match program.output().await {
                Err(ProcessError::Cancelled { .. }) => return,
                Err(error) => (HookOutcome::NotStarted(error.to_string()), String::new()),
                Ok(finished) => {
                    let outcome = if finished.timed_out {
                        HookOutcome::TimedOut
                    } else if finished.success() {
                        HookOutcome::Succeeded
                    } else {
                        HookOutcome::Failed(finished.exit().shell_code())
                    };
                    (outcome, finished.stdout_text())
                }
            };
            report(&HookReport {
                event,
                position: position + 1,
                outcome,
                output,
            });
        }
    }
}

/// What a hook is told about the command or tool call it runs around.
#[derive(Debug, Clone, Copy, Default)]
pub struct HookContext<'a> {
    /// The hook's working directory, and `GPT_WORK_DIR`. Without one the
    /// hook runs where this process is, and is told so.
    pub work_dir: Option<&'a Path>,
    /// `GPT_COMMAND`: the command line.
    pub command: Option<&'a str>,
    /// `GPT_TOOL`: the name of the tool being called.
    pub tool: Option<&'a str>,
    /// `GPT_EXIT_CODE`, for hooks that run afterwards.
    pub exit_code: Option<i32>,
    /// `GPT_DURATION_MS`, for hooks that run afterwards.
    pub duration: Option<Duration>,
    /// What the command or tool printed, given to the hook on its standard
    /// input.
    pub output: Option<&'a str>,
}

/// How one hook ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookOutcome {
    Succeeded,
    /// It exited with this status.
    Failed(i32),
    /// It was stopped after [`HOOK_TIMEOUT`].
    TimedOut,
    /// It could not be started; the text says why.
    NotStarted(String),
}

/// What became of one hook. The hook's command line is not part of it:
/// hook lines routinely carry credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookReport {
    pub event: HookEvent,
    /// Which of the event's hooks this is, counted from 1 in file order.
    pub position: usize,
    pub outcome: HookOutcome,
    /// What the hook printed, stdout and stderr together.
    pub output: String,
}

impl HookReport {
    /// One line that says what went wrong, when something did.
    pub fn failure(&self) -> Option<String> {
        let what = match &self.outcome {
            HookOutcome::Succeeded => return None,
            HookOutcome::Failed(status) => format!("exited with status {status}"),
            HookOutcome::TimedOut => {
                format!("stopped after {} seconds", HOOK_TIMEOUT.as_secs())
            }
            HookOutcome::NotStarted(why) => format!("could not start: {why}"),
        };
        Some(format!("hook {} #{} {what}", self.event, self.position))
    }
}

impl fmt::Debug for Hooks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Hook lines are the user's own shell commands and routinely carry
        // tokens (`curl -H 'Authorization: ...'`): show how many, not what.
        let mut out = f.debug_struct("Hooks");
        for event in HookEvent::ALL {
            out.field(event.as_str(), &self.commands(event).len());
        }
        out.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_names_are_the_configuration_keys() {
        let names: Vec<_> = HookEvent::ALL.into_iter().map(HookEvent::as_str).collect();
        assert_eq!(
            names,
            ["pre_command", "post_command", "pre_tool", "post_tool"]
        );
        assert_eq!(HookEvent::parse("post_tool"), Some(HookEvent::PostTool));
        assert_eq!(HookEvent::parse("Pre_Command"), Some(HookEvent::PreCommand));
        assert_eq!(HookEvent::parse("on_exit"), None);
    }

    #[test]
    fn commands_are_kept_per_event() {
        let mut hooks = Hooks::default();
        hooks
            .commands_mut(HookEvent::PreTool)
            .push("notify-send tool".to_string());
        assert_eq!(hooks.pre_tool, ["notify-send tool"]);
        assert_eq!(hooks.commands(HookEvent::PreTool), ["notify-send tool"]);
        assert!(hooks.commands(HookEvent::PostTool).is_empty());
    }

    #[test]
    fn debug_output_never_shows_a_hook_line() {
        let hooks = Hooks {
            pre_command: vec!["curl -H 'Authorization: Bearer hook-credential' https://x".into()],
            ..Hooks::default()
        };
        let shown = format!("{hooks:?}");
        assert_eq!(
            shown,
            "Hooks { pre_command: 1, post_command: 0, pre_tool: 0, post_tool: 0 }"
        );
    }

    #[test]
    fn a_report_says_what_went_wrong_without_the_hook_line() {
        let report = |outcome| HookReport {
            event: HookEvent::PostCommand,
            position: 2,
            outcome,
            output: String::new(),
        };
        assert_eq!(report(HookOutcome::Succeeded).failure(), None);
        assert_eq!(
            report(HookOutcome::Failed(3)).failure().unwrap(),
            "hook post_command #2 exited with status 3"
        );
        assert_eq!(
            report(HookOutcome::TimedOut).failure().unwrap(),
            "hook post_command #2 stopped after 30 seconds"
        );
        assert_eq!(
            report(HookOutcome::NotStarted("sh: command not found".into()))
                .failure()
                .unwrap(),
            "hook post_command #2 could not start: sh: command not found"
        );
    }

    /// Hooks are shell lines; these run them through `sh`.
    #[cfg(unix)]
    mod firing {
        use super::*;

        fn sh() -> Interpreter {
            Interpreter::for_user(Some("/bin/sh"))
        }

        fn hooks(event: HookEvent, lines: &[&str]) -> Hooks {
            let mut hooks = Hooks::default();
            hooks
                .commands_mut(event)
                .extend(lines.iter().map(|line| line.to_string()));
            hooks
        }

        async fn fired(
            hooks: &Hooks,
            event: HookEvent,
            context: &HookContext<'_>,
        ) -> Vec<HookReport> {
            let mut reports = Vec::new();
            hooks
                .fire(event, context, &sh(), &CancellationToken::new(), |report| {
                    reports.push(report.clone());
                })
                .await;
            reports
        }

        #[tokio::test]
        async fn hooks_run_in_file_order_and_are_told_the_event_and_the_command() {
            let dir = tempfile::tempdir().unwrap();
            let real = std::fs::canonicalize(dir.path()).unwrap();
            let hooks = hooks(
                HookEvent::PreCommand,
                &[
                    "printf 'first %s' \"$GPT_EVENT\"",
                    "printf '%s|%s|' \"$GPT_COMMAND\" \"$GPT_WORK_DIR\"; pwd -P",
                ],
            );
            let context = HookContext {
                work_dir: Some(&real),
                command: Some("ls -la"),
                ..HookContext::default()
            };
            let reports = fired(&hooks, HookEvent::PreCommand, &context).await;
            assert_eq!(reports.len(), 2);
            assert_eq!(
                (reports[0].position, reports[1].position),
                (1, 2),
                "{reports:?}"
            );
            assert_eq!(reports[0].output, "first pre_command");
            assert_eq!(
                reports[1].output,
                format!("ls -la|{0}|{0}\n", real.display())
            );
            assert!(reports.iter().all(|report| report.failure().is_none()));
        }

        #[tokio::test]
        async fn only_the_hooks_of_the_event_run() {
            let hooks = Hooks {
                pre_command: vec!["echo pre".into()],
                post_command: vec!["echo post".into()],
                pre_tool: vec!["echo pre-tool".into()],
                post_tool: vec!["echo post-tool".into()],
            };
            for (event, output) in [
                (HookEvent::PreCommand, "pre\n"),
                (HookEvent::PostCommand, "post\n"),
                (HookEvent::PreTool, "pre-tool\n"),
                (HookEvent::PostTool, "post-tool\n"),
            ] {
                let reports = fired(&hooks, event, &HookContext::default()).await;
                assert_eq!(reports.len(), 1, "{event}");
                assert_eq!(reports[0].event, event);
                assert_eq!(reports[0].output, output);
            }
        }

        #[tokio::test]
        async fn a_hook_that_runs_afterwards_gets_the_result() {
            let hooks = hooks(
                HookEvent::PostCommand,
                &["printf '%s %s ' \"$GPT_EXIT_CODE\" \"$GPT_DURATION_MS\"; cat"],
            );
            let context = HookContext {
                command: Some("make"),
                exit_code: Some(3),
                duration: Some(Duration::from_millis(1500)),
                output: Some("line one\nline two\n"),
                ..HookContext::default()
            };
            let reports = fired(&hooks, HookEvent::PostCommand, &context).await;
            assert_eq!(reports[0].output, "3 1500 line one\nline two\n");
        }

        #[tokio::test]
        async fn a_tool_hook_is_told_the_tool_and_nothing_that_does_not_apply() {
            let hooks = hooks(
                HookEvent::PreTool,
                &[
                    "printf '%s[%s][%s]' \"$GPT_TOOL\" \"${GPT_COMMAND-unset}\" \"${GPT_EXIT_CODE-unset}\"",
                ],
            );
            let context = HookContext {
                tool: Some("write_file"),
                ..HookContext::default()
            };
            let reports = fired(&hooks, HookEvent::PreTool, &context).await;
            assert_eq!(reports[0].output, "write_file[unset][unset]");
        }

        #[tokio::test]
        async fn a_failing_hook_is_reported_and_the_next_one_still_runs() {
            let hooks = hooks(
                HookEvent::PreCommand,
                &["echo to-stdout; echo to-stderr >&2; exit 3", "echo fine"],
            );
            let reports = fired(&hooks, HookEvent::PreCommand, &HookContext::default()).await;
            assert_eq!(reports.len(), 2);
            assert_eq!(reports[0].outcome, HookOutcome::Failed(3));
            assert!(reports[0].output.contains("to-stdout\n"));
            assert!(reports[0].output.contains("to-stderr\n"));
            assert_eq!(
                reports[0].failure().unwrap(),
                "hook pre_command #1 exited with status 3"
            );
            assert_eq!(reports[1].outcome, HookOutcome::Succeeded);
            assert_eq!(reports[1].output, "fine\n");
        }

        #[tokio::test]
        async fn a_hook_that_cannot_start_is_reported() {
            let dir = tempfile::tempdir().unwrap();
            let gone = dir.path().join("gone");
            let hooks = hooks(HookEvent::PreCommand, &["echo never"]);
            let context = HookContext {
                work_dir: Some(&gone),
                ..HookContext::default()
            };
            let reports = fired(&hooks, HookEvent::PreCommand, &context).await;
            assert_eq!(reports.len(), 1);
            match &reports[0].outcome {
                HookOutcome::NotStarted(why) => {
                    assert!(why.contains("does not exist"), "{why}");
                    assert!(!why.contains("echo never"), "{why}");
                }
                other => panic!("expected a hook that did not start, got {other:?}"),
            }
        }

        #[tokio::test]
        async fn a_hook_that_takes_too_long_is_stopped() {
            let hooks = hooks(
                HookEvent::PreCommand,
                &["echo begun; sleep 30", "echo next"],
            );
            let mut reports = Vec::new();
            let started = std::time::Instant::now();
            hooks
                .fire_within(
                    Duration::from_millis(300),
                    HookEvent::PreCommand,
                    &HookContext::default(),
                    &sh(),
                    &CancellationToken::new(),
                    |report| reports.push(report.clone()),
                )
                .await;
            assert!(started.elapsed() < Duration::from_secs(20));
            assert_eq!(reports[0].outcome, HookOutcome::TimedOut);
            assert_eq!(reports[0].output, "begun\n");
            assert_eq!(reports[1].outcome, HookOutcome::Succeeded);
        }

        #[tokio::test]
        async fn cancelling_skips_the_hooks_that_have_not_run() {
            let hooks = hooks(HookEvent::PreCommand, &["echo one", "echo two"]);
            let cancel = CancellationToken::new();
            cancel.cancel();
            let mut reports = Vec::new();
            hooks
                .fire(
                    HookEvent::PreCommand,
                    &HookContext::default(),
                    &sh(),
                    &cancel,
                    |report| reports.push(report.clone()),
                )
                .await;
            assert!(reports.is_empty(), "{reports:?}");
        }
    }
}
