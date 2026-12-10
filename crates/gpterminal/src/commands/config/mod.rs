//! `gpterminal config`: read and change settings through the registry of
//! `gpterminal-core`, so a value is validated the same way whether it comes
//! from `config set`, one of the 3.x `set-*` commands, the setup flow or a
//! GUI client.

use std::process::ExitCode;

use gpterminal_core::Failure;
use gpterminal_ui::components::{Spinner, Status};

use crate::cli::config::{ConfigArgs, ConfigCommand};
use crate::context::Ctx;

mod list;
mod rules;
mod set;
mod show;
mod usage;

pub(in crate::commands) use rules::{
    gateway_inherited, key_sent_elsewhere, overridden, overriding_variable,
    temperature_without_effect,
};

/// What stands in for the value of a setting that has none.
const UNSET: &str = "(unset)";

pub async fn run(ctx: &Ctx, args: &ConfigArgs) -> anyhow::Result<ExitCode> {
    if args.list_models && args.command.is_some() {
        // Checked here and not by clap: its rule for "an option or a
        // subcommand" also turns away the global options before a subcommand.
        return Err(
            Failure::usage("--list-models cannot be used with a subcommand of `config`")
                .with_hint("`gpterminal config models` lists the models")
                .into(),
        );
    }
    match &args.command {
        None if args.list_models => models(ctx).await,
        None | Some(ConfigCommand::Show) => show::run(ctx),
        Some(ConfigCommand::Get(args)) => get(ctx, &args.key),
        Some(ConfigCommand::List(args)) => list::run(ctx, args),
        Some(ConfigCommand::Usage(args)) => usage::run(ctx, args),
        Some(ConfigCommand::Models) => models(ctx).await,
        Some(ConfigCommand::Set(args)) => set::run(ctx, &args.key, args.value.as_deref()).await,
        Some(ConfigCommand::Unset(args)) => set::unset(ctx, &args.key),
        Some(ConfigCommand::Legacy(command)) => {
            let (key, value) = command.target();
            set::run(ctx, key, value).await
        }
    }
}

/// Says on standard error that the values about to be shown were made
/// without the config file. The commands that write to the file do not come
/// through here: the store refuses a file it cannot parse, with the same
/// message.
fn caution_about_ignored_file(ctx: &Ctx) -> anyhow::Result<()> {
    if let Some(problem) = ctx.config_problem() {
        ctx.term.err().show(&Status::caution(problem.caution()))?;
    }
    Ok(())
}

/// Prints the effective value alone on a line, for scripts. A secret is
/// shown masked; a setting without a value prints an empty line.
fn get(ctx: &Ctx, key: &str) -> anyhow::Result<ExitCode> {
    let entry = ctx.settings.entry(key)?;
    caution_about_ignored_file(ctx)?;
    ctx.term.out().line(entry.value.unwrap_or_default())?;
    Ok(ExitCode::SUCCESS)
}

/// One model id per line.
async fn models(ctx: &Ctx) -> anyhow::Result<ExitCode> {
    let client = ctx.client()?;
    let listed = {
        let _spinner = Spinner::start(&ctx.term, "listing models");
        client.list_models(&ctx.interrupts.token()).await
    };
    let out = ctx.term.out();
    for model in listed? {
        out.line(model)?;
    }
    Ok(ExitCode::SUCCESS)
}
