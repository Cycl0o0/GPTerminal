//! One module per command, each with a `run` that does the command's work
//! and returns the exit status.

use std::process::ExitCode;

use gpterminal_ui::components::Status;

use crate::cli::Configured;
use crate::context::Ctx;

pub mod abort;
pub mod agent;
pub mod chat;
pub mod code;
pub mod commit;
pub mod complete;
pub mod completion;
pub mod config;
pub mod doctor;
pub mod edit;
pub mod eval;
pub mod explain_diff;
pub mod fix;
pub mod gptdo;
pub mod imagine;
pub mod init;
pub mod learn;
pub mod memory;
pub mod read;
pub mod resume;
pub mod review;
pub mod risk;
pub mod run;
pub mod s2t;
pub mod serve;
pub mod sessions;
pub mod setup;
pub mod shell;
pub mod stats;
pub mod suggest;
pub mod t2s;
pub mod template;
pub mod translate;
pub mod update;
pub mod version;
pub mod vibe;

/// Runs a command that works with the settings, the saved state or a model.
pub async fn dispatch(ctx: &Ctx, command: &Configured) -> anyhow::Result<ExitCode> {
    match command {
        Configured::Chat(args) => {
            uses_model(ctx, "chat")?;
            chat::run(ctx, args).await
        }
        Configured::Learn(args) => {
            uses_model(ctx, "learn")?;
            learn::run(ctx, args).await
        }
        Configured::Vibe(args) => {
            uses_model(ctx, "vibe")?;
            vibe::run(ctx, args).await
        }
        Configured::Run(args) => {
            uses_model(ctx, "run")?;
            run::run(ctx, args).await
        }
        Configured::Fix(args) => {
            uses_model(ctx, "fix")?;
            fix::run(ctx, args).await
        }
        // A script that asked for the report gets one that carries the
        // problem, as from any other run that could not start.
        Configured::Gptdo(args) if args.json => {
            ctx.usage.set_command("gptdo");
            gptdo::run(ctx, args).await
        }
        Configured::Gptdo(args) => {
            uses_model(ctx, "gptdo")?;
            gptdo::run(ctx, args).await
        }
        Configured::Agent(args) => {
            uses_model(ctx, "agent")?;
            agent::run(ctx, args).await
        }
        // The local verdict needs no provider; the model's assessment asks
        // for a client, which is refused on a setting that could not be used.
        Configured::Risk(args) => {
            ctx.usage.set_command("risk");
            risk::run(ctx, args).await
        }
        Configured::Suggest(args) => {
            uses_model(ctx, "suggest")?;
            suggest::run(ctx, args).await
        }
        Configured::Code(args) => {
            uses_model(ctx, "code")?;
            code::run(ctx, args).await
        }
        Configured::Edit(args) => {
            uses_model(ctx, "edit")?;
            edit::run(ctx, args).await
        }
        Configured::Review(args) => {
            uses_model(ctx, "review")?;
            review::run(ctx, args).await
        }
        Configured::Commit(args) => {
            uses_model(ctx, "commit")?;
            commit::run(ctx, args).await
        }
        Configured::ExplainDiff(args) => {
            uses_model(ctx, "explain-diff")?;
            explain_diff::run(ctx, args).await
        }
        Configured::Translate(args) => {
            uses_model(ctx, "translate")?;
            translate::run(ctx, args).await
        }
        Configured::Read(args) => {
            uses_model(ctx, "read")?;
            read::run(ctx, args).await
        }
        Configured::Imagine(args) => {
            uses_model(ctx, "imagine")?;
            imagine::run(ctx, args).await
        }
        Configured::S2t(args) => {
            uses_model(ctx, "s2t")?;
            s2t::run(ctx, args).await
        }
        Configured::T2s(args) => {
            uses_model(ctx, "t2s")?;
            t2s::run(ctx, args).await
        }
        Configured::Serve(args) => {
            uses_model(ctx, "serve")?;
            serve::run(ctx, args).await
        }
        // `resume` names the command for the usage record itself, once it
        // knows what kind of session it continues, and needs no settings to
        // export one. Continuing a session asks for a client, which is where
        // a broken config file is refused.
        Configured::Resume(args) => resume::run(ctx, args).await,

        Configured::Sessions(args) => {
            works_without_config(ctx)?;
            sessions::run(ctx, args).await
        }
        Configured::Abort(args) => {
            works_without_config(ctx)?;
            abort::run(ctx, args).await
        }
        Configured::Memory(args) => {
            works_without_config(ctx)?;
            memory::run(ctx, args).await
        }
        Configured::Stats(args) => {
            works_without_config(ctx)?;
            stats::run(ctx, args).await
        }
        Configured::Template(args) => {
            works_without_config(ctx)?;
            template::run(ctx, args)
        }
        Configured::Update(args) => {
            works_without_config(ctx)?;
            update::run(ctx, args).await
        }
        Configured::Eval(args) => {
            works_without_config(ctx)?;
            eval::run(ctx, args).await
        }

        // These three say what is wrong with the config file themselves:
        // reporting it, or repairing it, is what they are for.
        Configured::Config(args) => config::run(ctx, args).await,
        Configured::Doctor(args) => doctor::run(ctx, args).await,
        Configured::Setup(args) => setup::run(ctx, args).await,
    }
}

/// For a command that sends something to a provider: refuses to run on a
/// setting that could not be used, and names the command for the usage
/// record (the names are keys of `usage.json` since 3.x).
fn uses_model(ctx: &Ctx, usage_name: &str) -> anyhow::Result<()> {
    ctx.require_config()?;
    ctx.usage.set_command(usage_name);
    Ok(())
}

/// For a command that only touches saved state: it runs on a broken config
/// file or variable too, and says what is being ignored.
fn works_without_config(ctx: &Ctx) -> anyhow::Result<()> {
    if let Some(problem) = ctx.config_problem() {
        ctx.term.err().show(&Status::caution(problem.caution()))?;
    }
    Ok(())
}
