//! `gpterminal setup`: a provider, its credential, a model and the shell
//! integration, asked for step by step and saved at the end.
//!
//! The questions and their order are in [`flow`]. This is what surrounds
//! them: the refusal where nobody can answer, the one write of everything
//! that was chosen, the line added to a startup file when the user said so,
//! and a summary that stays on the screen. The 3.x wizard ran on the
//! alternate screen, saved after every step and left nothing behind but
//! `Setup Complete!`, whatever had been configured.

use std::path::Path;
use std::process::ExitCode;

use gpterminal_core::paths::CONFIG_DIR_VAR;
use gpterminal_core::settings::{Overrides, ProviderKind};
use gpterminal_core::system::user_shell;
use gpterminal_core::{Failure, Settings};
use gpterminal_ui::Dismissed;
use gpterminal_ui::components::Status;

use crate::cli::setup::SetupArgs;
use crate::commands::config;
use crate::context::Ctx;
use crate::overview::{Readiness, readiness};

mod flow;
pub(in crate::commands) mod shell_rc;
pub(in crate::commands) mod state_dir;

use flow::{Answers, Flow};
use state_dir::Probe;

pub async fn run(ctx: &Ctx, _args: &SetupArgs) -> anyhow::Result<ExitCode> {
    // A file that does not parse cannot be added to: said before the first
    // question, not after the last.
    ctx.require_config()?;
    if !ctx.term.is_interactive() {
        return Err(Failure::usage("setup asks questions and needs a terminal")
            .with_hint(
                "without one, set each value with `gpterminal config set <key> <value>`; \
                 a key can be piped in, as in `gpterminal config set api_key < keyfile`",
            )
            .into());
    }
    can_be_saved(&ctx.store.path())?;
    let http = gpterminal_core::http::client()?;
    // Asking which shell this is may start `ps`.
    let env = ctx.env.clone();
    let shell = tokio::task::spawn_blocking(move || user_shell(env.as_ref())).await?;
    guided(ctx, Flow::new(ctx, http, shell)).await
}

/// Fails when `config_file` could not be written, which is also better
/// said before the first question than after the last: a key has been typed
/// and a model chosen by then. The file is replaced by a new one, so it is
/// its directory that has to take a file.
fn can_be_saved(config_file: &Path) -> Result<(), Failure> {
    let Some(directory) = config_file.parent() else {
        return Ok(());
    };
    let elsewhere = format!("name another directory with {CONFIG_DIR_VAR}");
    match state_dir::probe(directory) {
        Probe::Writable | Probe::Creatable => Ok(()),
        Probe::NotADirectory(found) => Err(Failure::new(format!(
            "the settings cannot be saved: {} is not a directory",
            found.display()
        ))
        .with_hint(format!("move it away, or {elsewhere}"))),
        Probe::Refused { at, error } => Err(Failure::new(format!(
            "the settings cannot be saved: {} cannot be written to",
            at.display()
        ))
        .with_hint(format!(
            "give yourself write access to that directory, or {elsewhere}"
        ))
        .with_source(error)),
    }
}

/// Asks, saves, and says what was done.
async fn guided(ctx: &Ctx, flow: Flow<'_>) -> anyhow::Result<ExitCode> {
    let err = ctx.term.err();
    err.show(&Status::info(
        "esc goes back a step and ctrl+c leaves; nothing is saved before the last step",
    ))?;
    let answers = match flow.run().await {
        Ok(answers) => answers,
        Err(error) => {
            if error.downcast_ref::<Dismissed>().is_some() {
                err.show(&Status::info("nothing was saved"))?;
            }
            return Err(error);
        }
    };
    save(ctx, &answers)?;
    integrate(ctx, &answers)?;
    ctx.term
        .out()
        .show(&Status::info("try `gpterminal chat`"))?;
    Ok(ExitCode::SUCCESS)
}

/// Writes every answer in one step and reports what is in force now.
fn save(ctx: &Ctx, answers: &Answers) -> anyhow::Result<()> {
    let changes = answers.changes();
    let borrowed: Vec<(&str, &str)> = changes
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect();
    let saved = ctx.store.set_many(&borrowed)?;
    let out = ctx.term.out();
    let err = ctx.term.err();
    let names: Vec<&str> = saved.iter().map(|saved| saved.key).collect();
    out.show(&Status::success(format!(
        "saved {} to {}",
        names.join(", "),
        ctx.store.path().display()
    )))?;

    // Read the way the next command will read it: a variable of the
    // environment outranks the file, and then what was just chosen is not
    // what will be used.
    let now = Settings::load(&ctx.paths, ctx.env.as_ref(), &Overrides::default())?;
    for name in &names {
        if let Some(variable) = config::overriding_variable(&now, name) {
            err.show(&Status::caution(config::overridden(variable, name)))?;
        }
    }
    match readiness(&now) {
        Readiness::Ready(summary) => out.show(&Status::success(summary))?,
        Readiness::Missing { what, hint } => {
            err.show(&Status::caution(format!("{what}; {hint}")))?
        }
    }
    if answers.provider == ProviderKind::OpenClaw {
        err.show(&Status::info(
            "the gateway is contacted when the first message is sent",
        ))?;
    } else if !answers.checked {
        err.show(&Status::caution(
            "the credential was not checked; `gpterminal doctor --online` checks it",
        ))?;
    }
    Ok(())
}

/// Adds the integration line to the startup file the user agreed to.
fn integrate(ctx: &Ctx, answers: &Answers) -> anyhow::Result<()> {
    let Some((file, shell)) = &answers.startup_file else {
        return Ok(());
    };
    let shown = shell_rc::shown(file, &ctx.paths);
    shell_rc::append(file, *shell).map_err(|error| {
        Failure::new(format!("cannot add the line to {shown}"))
            .with_hint(format!(
                "the settings are saved; add `{}` to the file yourself",
                shell_rc::line(*shell)
            ))
            .with_source(error)
    })?;
    ctx.term.out().show(&Status::success(format!(
        "added the shell integration to {shown}; a new terminal loads it"
    )))?;
    Ok(())
}

#[cfg(test)]
mod tests;
