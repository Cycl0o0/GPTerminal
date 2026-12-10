//! `gpterminal risk <command>`: what the local policy decides about a
//! command, and what a model makes of it. Nothing is run.
//!
//! The policy's verdict is the one that gates execution everywhere else,
//! and it is known at once and without a provider. The model's assessment
//! is advice beside it. When the assessment cannot be had the verdict is
//! still shown, and the command fails with the reason.
//!
//! The text keeps the lines 3.x printed (`Evaluating risk of:`,
//! `Risk Score: 7/10 [DANGER]`, `Risks:`), with the policy line added
//! under the first. On a terminal the policy line and the score carry the
//! colour of what they say; into a pipe the same lines are plain.
//! `--json` is the form for programs.

use std::process::ExitCode;

use anyhow::Context as _;
use gpterminal_ai::Client;
use gpterminal_ai::assist::{self, Assessment, Host, RiskLevel};
use gpterminal_core::Failure;
use gpterminal_exec::{Decision, Verdict};
use gpterminal_ui::Role;
use gpterminal_ui::components::Spinner;
use serde::Serialize;

use super::run::executor::Executor;
use super::run::{QUICK_DEADLINE, piped};
use crate::cli::risk::RiskArgs;
use crate::context::Ctx;
use crate::json;

pub async fn run(ctx: &Ctx, args: &RiskArgs) -> anyhow::Result<ExitCode> {
    let mut command = args.command();
    if command.trim().is_empty()
        && let Some(piped) = piped::standard_input(ctx).await?
    {
        command = String::from_utf8_lossy(&piped).into_owned();
    }
    let command = command.trim();
    if command.is_empty() {
        return Err(Failure::usage("no command given")
            .with_hint("name the command: `gpterminal risk rm -rf ./build`, or pipe it in")
            .into());
    }
    let client = ctx
        .client()
        .map(|client| client.with_deadline(QUICK_DEADLINE));
    assess(ctx, &Executor::new(ctx), client, command, args.json).await
}

/// The `--json` document. `policy` has the shape serve mode gives it in an
/// approval request, `risk` the shape of the 3.x risk object.
#[derive(Debug, Serialize)]
struct Report<'a> {
    command: &'a str,
    policy: PolicyReport<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    risk: Option<&'a Assessment>,
    /// Why there is no `risk`.
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Serialize)]
struct PolicyReport<'a> {
    decision: Decision,
    reasons: &'a [String],
}

/// Shows the verdict on `command` and the model's assessment. `client` is
/// what the settings gave: without a usable provider the verdict is still
/// worth having.
pub(crate) async fn assess(
    ctx: &Ctx,
    executor: &Executor,
    client: anyhow::Result<Client>,
    command: &str,
    as_json: bool,
) -> anyhow::Result<ExitCode> {
    let verdict = executor.classify(command);
    let out = ctx.term.out();
    if !as_json {
        out.text(format!("Evaluating risk of: {command}"))?;
        let stated = match verdict.decision() {
            Decision::Allowed => Role::Success,
            Decision::NeedsConfirm => Role::Caution,
            Decision::Denied => Role::Danger,
        };
        out.styled(stated, &policy_line(&verdict))?;
    }

    let assessed = match client {
        Ok(client) => {
            let host = Host {
                system: ctx.system().await,
                interpreter: executor.interpreter(),
            };
            let spinner = Spinner::start(&ctx.term, "assessing the command");
            let assessed = assist::assess(&client, &host, command, &ctx.interrupts.token()).await;
            drop(spinner);
            assessed.map_err(anyhow::Error::from)
        }
        Err(error) => Err(error),
    };

    if as_json {
        // An interrupted run owes nobody a document. Any other failure is
        // in the document for the program that reads it and, with its
        // hint, on standard error for the person who started it.
        if assessed.is_ok() || !ctx.interrupts.token().is_cancelled() {
            json::print(
                &out,
                &Report {
                    command: &ctx.redactor.redact(command),
                    policy: PolicyReport {
                        decision: verdict.decision(),
                        reasons: verdict.reasons(),
                    },
                    risk: assessed.as_ref().ok(),
                    error: assessed
                        .as_ref()
                        .err()
                        .map(|error| ctx.redactor.redact(&error.to_string()).into_owned()),
                },
            )?;
        }
        return assessed.map(|_| ExitCode::SUCCESS);
    }

    // The verdict above stands whatever happens here; the error says which
    // part is missing, and why: the local verdict needs no provider.
    let assessment = assessed.context("the model's assessment could not be made")?;
    let level = assessment.level();
    out.blank()?;
    out.styled(
        match level {
            RiskLevel::Safe => Role::Success,
            RiskLevel::Caution => Role::Caution,
            RiskLevel::Danger => Role::Danger,
        },
        &format!(
            "Risk Score: {}/10 [{}]",
            assessment.score,
            level.as_str().to_uppercase()
        ),
    )?;
    out.line(assessment.summary.as_str())?;
    if !assessment.risks.is_empty() {
        out.blank()?;
        out.line("Risks:")?;
        let bullet = if out.caps().tty {
            out.glyphs().bullet
        } else {
            "-"
        };
        for risk in &assessment.risks {
            out.line(format!("  {bullet} {risk}"))?;
        }
    }
    out.blank()?;
    Ok(ExitCode::SUCCESS)
}

/// `Policy: needs_confirm (uses sudo)`, the decision under the name
/// `eval` and `gptdo --json` give it.
fn policy_line(verdict: &Verdict) -> String {
    if verdict.reasons().is_empty() {
        format!("Policy: {}", verdict.decision())
    } else {
        format!("Policy: {} ({})", verdict.decision(), verdict.reason_line())
    }
}

// These state verdicts of the POSIX policy, on the bench of `run/tests.rs`.
#[cfg(all(test, unix))]
mod tests;
