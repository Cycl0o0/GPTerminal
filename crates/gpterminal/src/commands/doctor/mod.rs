//! `gpterminal doctor`: whether GPTerminal can work as configured, and how
//! the safety switches stand.
//!
//! The report is a list of named checks, each `ok`, `warn` or `fail`. The
//! JSON form, the eight check names of 3.x and the exit status (1 when a
//! check fails, warnings change nothing) are what scripts rely on; the
//! checks 4.0 adds come after the old ones under names of their own. A
//! check that finds something says in its detail what to run.
//!
//! Everything is read locally unless `--online` is given, which adds one
//! model-list request.

use std::process::ExitCode;
use std::time::Duration;

use gpterminal_ai::{AiError, Client, TimeoutStage};
use gpterminal_core::error::exit;
use gpterminal_core::settings::ProviderKind;
use gpterminal_core::system::user_shell;
use gpterminal_core::{Failure, Redactor, Settings};
use gpterminal_ui::components::{Spinner, Status};
use gpterminal_ui::units::counted;
use gpterminal_ui::{Glyphs, layout};
use serde::Serialize;

use crate::cli::doctor::DoctorArgs;
use crate::context::Ctx;
use crate::json;
use crate::report::failure_of;

mod checks;

pub(in crate::commands) use checks::shell_word;

/// How long the request of `--online` may take, retries included.
const ONLINE_DEADLINE: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Level {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Check {
    name: &'static str,
    status: Level,
    detail: String,
}

/// The shape of `doctor --json` since 3.x.
#[derive(Debug, Serialize)]
struct Report {
    /// No check failed.
    ok: bool,
    checks: Vec<Check>,
}

impl Report {
    /// Details repeat settings, paths and what a server answered, and the
    /// report is made to be pasted into an issue: credentials are masked in
    /// both of its forms.
    fn new(mut checks: Vec<Check>, redactor: &Redactor) -> Report {
        for check in &mut checks {
            check.detail = redactor.redact(&check.detail).into_owned();
        }
        Report {
            ok: checks.iter().all(|check| check.status != Level::Fail),
            checks,
        }
    }

    fn count(&self, level: Level) -> usize {
        self.checks
            .iter()
            .filter(|check| check.status == level)
            .count()
    }

    /// One line per check, the names in a column, then the verdict.
    fn lines(&self, glyphs: &Glyphs) -> Vec<Status> {
        let name_width = self
            .checks
            .iter()
            .map(|check| check.name.len())
            .max()
            .unwrap_or(0);
        let glyph = |level| match level {
            Level::Ok => glyphs.success,
            Level::Warn => glyphs.caution,
            Level::Fail => glyphs.failure,
        };
        // The glyphs of an ASCII terminal are not equally wide (`ok`, `!`,
        // `x`): after a narrower one the name starts further in, so that
        // the names and the details each stand in one column.
        let glyph_width = [Level::Ok, Level::Warn, Level::Fail]
            .map(|level| layout::width(glyph(level)))
            .into_iter()
            .max()
            .unwrap_or(0);
        self.checks
            .iter()
            .map(|check| {
                let indent = glyph_width - layout::width(glyph(check.status));
                let line = format!(
                    "{:indent$}{:<name_width$}  {}",
                    "", check.name, check.detail
                );
                match check.status {
                    Level::Ok => Status::success(line),
                    Level::Warn => Status::caution(line),
                    Level::Fail => Status::failure(line),
                }
            })
            .collect()
    }

    fn verdict(&self) -> Status {
        let warnings = match self.count(Level::Warn) {
            0 => String::new(),
            count => format!(", {}", counted(count, "warning", "warnings")),
        };
        match self.count(Level::Fail) {
            0 => Status::success(format!("all required checks passed{warnings}")),
            failed => Status::failure(format!(
                "{} failed{warnings}",
                counted(failed, "required check", "required checks")
            )),
        }
    }
}

pub async fn run(ctx: &Ctx, args: &DoctorArgs) -> anyhow::Result<ExitCode> {
    // Asking which shell this is may start `ps`.
    let env = ctx.env.clone();
    let shell = tokio::task::spawn_blocking(move || user_shell(env.as_ref())).await?;
    let mut checks = checks::offline(&checks::Scene {
        settings: &ctx.settings,
        paths: &ctx.paths,
        env: ctx.env.as_ref(),
        config_file: ctx.store.path(),
        config_problem: ctx.config_problem(),
        work_dir: std::env::current_dir().ok(),
        shell: &shell,
        has_program: &|name| gpterminal_exec::find_program(name).is_some(),
    });
    if args.online {
        checks.push(online(ctx, || ctx.client()).await?);
    }

    let report = Report::new(checks, &ctx.redactor);
    let out = ctx.term.out();
    if args.json {
        json::print(&out, &report)?;
    } else {
        for line in report.lines(out.glyphs()) {
            out.show(&line)?;
        }
        out.blank()?;
        out.show(&report.verdict())?;
    }
    Ok(ExitCode::from(if report.ok {
        exit::SUCCESS
    } else {
        exit::FAILURE
    }))
}

const ONLINE: &str = "online";

/// One model-list request with the credential as configured: the only way
/// to tell a key that is set from a key that works. `connect` makes the
/// client. `Err` is an interruption; every other outcome is a check.
async fn online(
    ctx: &Ctx,
    connect: impl FnOnce() -> anyhow::Result<Client>,
) -> anyhow::Result<Check> {
    if ctx.config_problem().is_some() {
        return Ok(Check::fail(
            ONLINE,
            "not tried: the problem under config_file has to be fixed first",
        ));
    }
    if ctx.settings.provider() == ProviderKind::OpenClaw {
        return Ok(Check::warn(
            ONLINE,
            "not tried: an OpenClaw gateway is contacted only when a message is sent",
        ));
    }
    let client = match connect() {
        Ok(client) => client.with_deadline(ONLINE_DEADLINE),
        Err(error) => return Ok(Check::fail(ONLINE, described(&failure_of(error)))),
    };
    let listed = {
        let _spinner = Spinner::start(&ctx.term, "listing models");
        client.list_models(&ctx.interrupts.token()).await
    };
    match listed {
        Ok(models) => Ok(listed_check(&ctx.settings, &models)),
        Err(AiError::Cancelled) => Err(AiError::Cancelled.into()),
        Err(AiError::Timeout { stage }) => {
            Ok(Check::fail(ONLINE, unanswered(&ctx.settings, stage)))
        }
        Err(error) => Ok(Check::fail(ONLINE, described(&failure_of(error.into())))),
    }
}

/// The model list did not come in time. The error's own next steps are
/// meant for a conversation: one is a faster model, and listing the models
/// involves none; the other is this very command. What helps here is
/// knowing which address stayed silent.
fn unanswered(settings: &Settings, stage: TimeoutStage) -> String {
    let provider = settings.provider();
    let endpoint = settings.base_url(provider).map_or_else(
        || format!("the {provider} endpoint"),
        |url| Redactor::new().redact_url(&url),
    );
    match stage {
        TimeoutStage::Connect => {
            format!("could not connect to {endpoint} in time; check the address and the network")
        }
        TimeoutStage::Response => format!(
            "{endpoint} stopped answering while it listed its models; check the server, then try again"
        ),
        TimeoutStage::Deadline => format!(
            "{endpoint} did not answer the model list within {} s; check the address and the server, then try again",
            ONLINE_DEADLINE.as_secs()
        ),
    }
}

/// What the list of models says about the configuration.
fn listed_check(settings: &Settings, models: &[String]) -> Check {
    let provider = settings.provider();
    let count = match models.len() {
        1 => "1 model".to_string(),
        count => format!("{count} models"),
    };
    // Only the vendor's own list says what the vendor serves: a gateway or
    // a local server often takes ids it does not list (`llama3` for
    // `llama3:latest`).
    if !settings.uses_vendor_endpoint(provider) {
        return Check::ok(
            ONLINE,
            format!("the {provider} endpoint answered and lists {count}"),
        );
    }
    let model = settings.model();
    let wanted = model.strip_prefix("models/").unwrap_or(model);
    if models.iter().any(|listed| listed == wanted) {
        Check::ok(
            ONLINE,
            format!("{provider} accepted the credential; {model} is one of the {count} it lists"),
        )
    } else {
        Check::warn(
            ONLINE,
            format!(
                "{provider} accepted the credential, but {model} is not among the {count} it lists; \
                 `gpterminal config models` shows them"
            ),
        )
    }
}

/// A failure on one line: what happened, and the next step when there is one.
fn described(failure: &Failure) -> String {
    match failure.hint() {
        Some(hint) => format!("{}; {hint}", failure.message()),
        None => failure.message().to_string(),
    }
}

#[cfg(test)]
mod tests;
