//! `run_command`: a shell line from the model.
//!
//! The line is classified by the local policy before anything else. What
//! the policy denies does not run in any mode; the rest goes through the
//! approval matrix and then, as an authorisation obtained from the verdict,
//! to the runner, which applies the time limit and the output cap, kills
//! the whole process tree on a timeout or a cancellation and fires the
//! user's command hooks.

use std::future::Future;
use std::path::Path;

use gpterminal_exec::{Authorized, Consent, Run, RunError, RunEvent, RunOutput, Verdict};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::mpsc;

use super::{Call, Flow, Reply, Tools, lock, parse};
use crate::approval::{Action, ApprovalRequest, CommandRequest};

const PLAN_NOTICE: &str = "Command not run: plan mode is read-only. Describe it in your plan; it \
                           will run after the plan is approved.";

#[derive(Deserialize)]
struct CommandArgs {
    command: String,
}

impl Tools {
    pub(super) async fn run_command(&self, arguments: Value, call: &mut Call<'_>) -> Flow {
        let args: CommandArgs = parse(arguments)?;
        let line = args.command.trim();
        if line.is_empty() {
            return Err(Reply::error("command cannot be empty"));
        }
        let verdict = self.policy.classify(line);
        let cwd = self.cwd();
        let consent = self.permit_command(&verdict, &cwd, call).await?;
        let authorized = verdict.authorize(consent).map_err(Reply::error)?;

        let (run, mut live) = self.live_run(&authorized, &cwd, call);
        let previous = lock(&self.dirs).previous.clone();
        let moved = live
            .forward_during(
                run.change_directory(self.home.as_deref(), previous.as_deref()),
                call,
            )
            .await;
        let heading = format!("Command: {line}");
        let report = |code: i32, output: &str| {
            Reply::ok(format!("{heading}\nExit code: {code}\nOutput:\n{output}"))
                .with_exit_code(code)
        };
        match moved {
            Err(error) => Err(run_failure("run command", &heading, error)),
            Ok(Some(Ok(dir))) => {
                let outside = match self.workspace.resolve(&dir, "") {
                    Ok(_) => String::new(),
                    Err(_) => format!(
                        " (outside the workspace: file tools still reach only {})",
                        self.workspace.root().display()
                    ),
                };
                let said = format!("Working directory is now {}{outside}", dir.display());
                let mut dirs = lock(&self.dirs);
                dirs.previous = Some(std::mem::replace(&mut dirs.current, dir));
                Ok(report(0, &said))
            }
            Ok(Some(Err(refused))) => Ok(report(1, &refused.to_string())),
            Ok(None) => match live.forward_during(run.output(), call).await {
                Ok(finished) => {
                    let code = finished.exit.shell_code();
                    Ok(report(code, &self.output_text(&finished)))
                }
                Err(error) => Err(run_failure("run command", &heading, error)),
            },
        }
    }

    /// Whether the line may run, and on what consent.
    async fn permit_command(
        &self,
        verdict: &Verdict,
        cwd: &Path,
        call: &mut Call<'_>,
    ) -> Result<Consent, Reply> {
        if let Err(denied) = verdict.authorize(Consent::Flag) {
            return Err(Reply::denied(format!("Error: {denied}")));
        }
        if !self.writable && !verdict.is_read_only() {
            return Err(Reply::denied(
                "Error: this command is not allowed in read-only chat mode: only commands that \
                 inspect state can run here",
            ));
        }
        self.permit(
            call,
            Action::command(verdict),
            PLAN_NOTICE,
            "Command rejected by user.",
            || {
                ApprovalRequest::Command(CommandRequest {
                    verdict: verdict.clone(),
                    cwd: cwd.to_path_buf(),
                    outside_paths: self.outside_workspace(verdict, cwd),
                })
            },
        )
        .await
    }

    /// The paths the policy saw the line reach, less those that lie in the
    /// workspace. A path the policy could not spell out is kept as written.
    fn outside_workspace(&self, verdict: &Verdict, cwd: &Path) -> Vec<String> {
        verdict
            .outside_paths()
            .iter()
            .filter(|written| {
                let path = match (written.strip_prefix("~/"), &self.home) {
                    (Some(under_home), Some(home)) => home.join(under_home),
                    _ => Path::new(written.as_str()).to_path_buf(),
                };
                let plain = path.is_absolute() || written.starts_with("..");
                !(plain && self.workspace.resolve(cwd, &path).is_ok())
            })
            .cloned()
            .collect()
    }

    /// A run of `authorized` in `cwd` whose output and hook failures are
    /// passed on while it lasts.
    ///
    /// The runner's sink has to be `'static` and the call's progress sink is
    /// borrowed, so what the command reports crosses a queue. The queue
    /// stays short without a limit of its own: [`Live::forward_during`]
    /// empties it before it lets the process be read again. Nothing is left
    /// out of the live view, and a progress sink that is slow holds the
    /// command back, as a slow terminal does.
    pub(super) fn live_run<'a>(
        &'a self,
        authorized: &'a Authorized,
        cwd: &Path,
        call: &Call<'_>,
    ) -> (Run<'a>, Live) {
        let (output, output_rx) = mpsc::unbounded_channel();
        let (notices, notices_rx) = mpsc::unbounded_channel();
        let live = Live {
            output: output_rx,
            notices: notices_rx,
            pending: Vec::new(),
        };
        // A send fails only once the receiving end is gone, and then
        // nobody is left to show the output to.
        let run = self
            .runner
            .command(authorized)
            .current_dir(cwd)
            .cancel(call.cancel.clone())
            .on_event(move |event| match event {
                RunEvent::Output(bytes) => {
                    let _ = output.send(bytes.to_vec());
                }
                RunEvent::Hook(report) => {
                    if let Some(failure) = report.failure() {
                        let _ = notices.send(failure);
                    }
                }
            });
        (run, live)
    }

    /// The output of a finished command as the model reads it.
    pub(super) fn output_text(&self, finished: &RunOutput) -> String {
        let output = finished.output.trim();
        let mut text = if output.is_empty() {
            "(no output)".to_owned()
        } else {
            output.to_owned()
        };
        if let (true, Some(limit)) = (finished.exit.timed_out, self.command_timeout) {
            text.push_str(&format!(
                "\n[stopped: the command ran longer than {} seconds]",
                limit.as_secs()
            ));
        }
        text
    }
}

/// What a command that did not finish leaves the model to read. `heading`
/// is the first line of the result the command would have had.
pub(super) fn run_failure(what: &str, heading: &str, error: RunError) -> Reply {
    match error {
        RunError::Cancelled { output, .. } => {
            let mut reply = Reply::cancelled();
            let output = output.trim();
            reply.text = if output.is_empty() {
                format!("{heading}\nCancelled before it finished.")
            } else {
                format!("{heading}\nCancelled before it finished.\nOutput:\n{output}")
            };
            reply
        }
        error if error.is_cancelled() => Reply::cancelled(),
        error => Reply::error(format!("{what}: {error}")),
    }
}

/// The receiving end of what a running command reports.
pub(super) struct Live {
    output: mpsc::UnboundedReceiver<Vec<u8>>,
    notices: mpsc::UnboundedReceiver<String>,
    /// The first bytes of a character whose rest has not arrived yet.
    pending: Vec<u8>,
}

impl Live {
    /// Drives `work` to its end and hands what the command prints and what
    /// its hooks report to the call's progress sink as it arrives. What is
    /// queued is handed on first, and only then is `work`, which reads the
    /// process, polled again.
    pub(super) async fn forward_during<T>(
        &mut self,
        work: impl Future<Output = T> + Send,
        call: &Call<'_>,
    ) -> T {
        tokio::pin!(work);
        let result = loop {
            tokio::select! {
                biased;
                Some(bytes) = self.output.recv() => self.forward(&bytes, call),
                Some(notice) = self.notices.recv() => call.progress.notice(call.id, &notice),
                result = &mut work => break result,
            }
        };
        while let Ok(bytes) = self.output.try_recv() {
            self.forward(&bytes, call);
        }
        while let Ok(notice) = self.notices.try_recv() {
            call.progress.notice(call.id, &notice);
        }
        result
    }

    fn forward(&mut self, bytes: &[u8], call: &Call<'_>) {
        let text = decode(&mut self.pending, bytes);
        if !text.is_empty() {
            call.progress.output(call.id, &text);
        }
    }
}

/// The text of `bytes` after what was `pending`. Output arrives in pieces
/// that may end inside a character; its first bytes wait in `pending` for
/// the rest.
fn decode(pending: &mut Vec<u8>, bytes: &[u8]) -> String {
    pending.extend_from_slice(bytes);
    let mut text = String::new();
    let mut rest = pending.as_slice();
    let unfinished = loop {
        match std::str::from_utf8(rest) {
            Ok(valid) => {
                text.push_str(valid);
                break 0;
            }
            Err(error) => {
                let (valid, after) = rest.split_at(error.valid_up_to());
                text.push_str(&String::from_utf8_lossy(valid));
                match error.error_len() {
                    Some(invalid) => {
                        text.push('\u{fffd}');
                        rest = &after[invalid..];
                    }
                    None => break after.len(),
                }
            }
        }
    };
    pending.drain(..pending.len() - unfinished);
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_character_split_between_two_pieces_of_output_is_put_together() {
        let mut pending = Vec::new();
        let euro = "€".as_bytes();
        assert_eq!(decode(&mut pending, &[b'a', euro[0]]), "a");
        assert_eq!(decode(&mut pending, &euro[1..2]), "");
        assert_eq!(decode(&mut pending, &[euro[2], b'b']), "€b");
        assert!(pending.is_empty());
    }

    #[test]
    fn bytes_that_are_no_text_do_not_hold_up_what_follows() {
        let mut pending = Vec::new();
        assert_eq!(
            decode(&mut pending, b"ok \xFF\xFE done"),
            "ok \u{fffd}\u{fffd} done"
        );
        assert!(pending.is_empty());
    }
}
