//! `gpterminal template`: list the user's prompt templates, write a starter,
//! and run one by name.

use std::process::ExitCode;

use clap::CommandFactory as _;
use gpterminal_core::Failure;
use gpterminal_core::suggest::closest;
use gpterminal_ui::components::{Status, Table};

use crate::cli::Cli;
use crate::cli::template::{TemplateArgs, TemplateCommand, TemplateRun, is_builtin};
use crate::context::Ctx;
use crate::templates::{self, Skipped, Templates};

mod run;

/// `template list` and `template create`. Both work on a config file that
/// cannot be read; running a template does not, and is not dispatched here.
pub fn run(ctx: &Ctx, args: &TemplateArgs) -> anyhow::Result<ExitCode> {
    match &args.command {
        None | Some(TemplateCommand::List) => list(ctx),
        Some(TemplateCommand::Create(args)) => create(ctx, &args.name),
    }
}

/// Runs a template: the entry point for `template run <name>` and for the
/// template's own command, `gpterminal <name>`.
pub async fn run_template(ctx: &Ctx, run: &TemplateRun) -> anyhow::Result<ExitCode> {
    ctx.require_config()?;
    ctx.usage
        .set_command(&format!("template:{}", run.template.name));
    run::run(ctx, run).await
}

fn load(ctx: &Ctx) -> anyhow::Result<Templates> {
    let dir = ctx.paths.templates_dir();
    Templates::load(&dir).map_err(|error| {
        Failure::new(format!("cannot read the templates in {}", dir.display()))
            .with_source(error)
            .into()
    })
}

/// Says on standard error which files were left out and why.
pub(crate) fn report_skipped(ctx: &Ctx, skipped: &[Skipped]) -> anyhow::Result<()> {
    for file in skipped {
        ctx.term.err().show(&Status::caution(format!(
            "skipping {}: {}",
            file.path.display(),
            file.reason
        )))?;
    }
    Ok(())
}

fn list(ctx: &Ctx) -> anyhow::Result<ExitCode> {
    let templates = load(ctx)?;
    report_skipped(ctx, &templates.skipped)?;
    let out = ctx.term.out();
    if templates.usable.is_empty() {
        ctx.term.err().show(&Status::info(format!(
            "no templates in {}; create one with `gpterminal template create <name>`",
            ctx.paths.templates_dir().display()
        )))?;
        return Ok(ExitCode::SUCCESS);
    }
    let tree = Cli::command();
    let mut table = Table::new(["name", "description", "run with"]);
    for template in &templates.usable {
        let name = &template.name;
        // A built-in command of the same name wins; the template is still
        // reachable through `template run`.
        let invocation = if is_builtin(&tree, name) {
            format!("gpterminal template run {name}  (a built-in command is named {name})")
        } else {
            format!("gpterminal {name}")
        };
        table.row([name.clone(), template.description.clone(), invocation]);
    }
    out.show(&table)?;
    Ok(ExitCode::SUCCESS)
}

fn create(ctx: &Ctx, name: &str) -> anyhow::Result<ExitCode> {
    if is_builtin(&Cli::command(), name) {
        return Err(Failure::usage(format!(
            "{name} is a built-in command and cannot be a template name"
        ))
        .with_hint("choose a name no command has; `gpterminal --help` lists them")
        .into());
    }
    let path = templates::create(&ctx.paths.templates_dir(), ctx.paths.config_dir(), name)?;
    let out = ctx.term.out();
    out.show(&Status::success(format!(
        "created template {}",
        path.display()
    )))?;
    out.show(&Status::info(format!(
        "edit the file, then run it with `gpterminal {name} <input>`"
    )))?;
    Ok(ExitCode::SUCCESS)
}

/// The error for a name given to `template run` that no usable template
/// has. When a file of that name was skipped, the reason it was skipped is
/// the useful thing to say.
pub(crate) fn unknown_template(templates: &Templates, name: &str) -> Failure {
    if let Some(file) = templates.skipped_file_of(name) {
        return unusable(file, name);
    }
    let names = templates
        .usable
        .iter()
        .map(|template| template.name.as_str());
    let listed = "`gpterminal template list` shows the templates";
    Failure::usage(format!("no template is named {name}")).with_hint(match closest(names, name) {
        Some(close) => format!("did you mean `{close}`? {listed}"),
        None => listed.to_string(),
    })
}

/// The error for calling the template a skipped file would have been.
pub(crate) fn unusable(file: &Skipped, name: &str) -> Failure {
    Failure::new(format!(
        "the template {name} cannot be used: {}",
        file.reason
    ))
    .with_hint(format!("fix {}", file.path.display()))
}
