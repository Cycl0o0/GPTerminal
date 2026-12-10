//! The `gptdo --json` run report, schema version 1.
//!
//! Programs written against 3.x read it: field names, types and the rules
//! for leaving a field out are the ones 3.x had. `steps` is `null` rather
//! than `[]` when no command step ran, as Go wrote a nil slice. The one
//! addition is a command's `error`: for a command that could not be
//! started, which 3.x reported as `ran: true` with exit code -1, and for
//! one that was stopped before its end.

use std::borrow::Cow;

use gpterminal_core::Redactor;
use gpterminal_exec::Decision;
use serde::{Serialize, Serializer};

pub(crate) const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct RunReport {
    pub(crate) schema_version: u32,
    pub(crate) request: String,
    /// The directory the run started in; a later `cd` does not change it.
    /// Empty when it could not be told, which keeps a run from starting.
    pub(crate) cwd: String,
    #[serde(serialize_with = "null_when_empty")]
    pub(crate) steps: Vec<StepReport>,
    /// The model declared the task done.
    pub(crate) completed: bool,
    /// The run ended on an error before that.
    pub(crate) aborted: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct StepReport {
    /// The number of the planning call, from 1. The reply that ends the run
    /// proposes no command and has no entry.
    pub(crate) index: u32,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) message: String,
    pub(crate) proposed_commands: Vec<String>,
    /// The commands that were reached, in order. Those after the first one
    /// that was denied, declined or failed are absent.
    pub(crate) commands: Vec<CommandReport>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct CommandReport {
    pub(crate) command: String,
    pub(crate) decision: Decision,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) reasons: Vec<String>,
    pub(crate) ran: bool,
    /// As a shell reports it: `128 + n` for a signal, 124 at the time limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) exit_code: Option<i32>,
    /// Standard output and error as one text, secrets masked.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) output: String,
    /// Why an approved command did not run, or did not run to its end.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<String>,
}

impl RunReport {
    pub(crate) fn new(request: &str, cwd: &str) -> RunReport {
        RunReport {
            schema_version: SCHEMA_VERSION,
            request: request.to_owned(),
            cwd: cwd.to_owned(),
            steps: Vec::new(),
            completed: false,
            aborted: false,
            summary: String::new(),
            error: None,
        }
    }

    /// Masks the secrets in every text of the report. The model is sent
    /// its conversation masked, but what it wrote back (a command, a
    /// message) can still spell out a secret it was given another way.
    pub(crate) fn mask(&mut self, redactor: &Redactor) {
        let mask = |text: &mut String| {
            if let Cow::Owned(masked) = redactor.redact(text) {
                *text = masked;
            }
        };
        mask(&mut self.request);
        mask(&mut self.summary);
        self.error.iter_mut().for_each(mask);
        for step in &mut self.steps {
            mask(&mut step.message);
            step.proposed_commands.iter_mut().for_each(mask);
            for command in &mut step.commands {
                mask(&mut command.command);
                mask(&mut command.output);
                command.reasons.iter_mut().for_each(mask);
                command.error.iter_mut().for_each(mask);
            }
        }
    }

    /// Whether a command that ran ended in a failure.
    pub(crate) fn has_failed_command(&self) -> bool {
        self.steps
            .iter()
            .flat_map(|step| &step.commands)
            .any(|command| command.ran && command.exit_code != Some(0))
    }
}

fn null_when_empty<S: Serializer>(
    steps: &Vec<StepReport>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    if steps.is_empty() {
        serializer.serialize_none()
    } else {
        steps.serialize(serializer)
    }
}
