//! `template list|create|run`, and the command line of a template itself.
//!
//! A template is a YAML file the user wrote; its command line (the input
//! words and one `--var-<name>` option per variable) exists only once the
//! file has been read. [`invocation`] builds that command line, and it is
//! grafted onto the tree twice: at the top level, so `gpterminal <name> ...`
//! works and shows up in help, and under `template run`, which exists only
//! in the tree that knows the templates ([`run_command`]). Either way the
//! whole line is read by one parser, so `--` and the global options mean
//! under `template run` what they mean everywhere else.

use std::collections::BTreeMap;

use clap::{Arg, ArgAction, ArgMatches, Args, Subcommand};

use super::help::examples;
use gpterminal_core::system::single_spaced;

use crate::templates::{Template, Templates};

#[derive(Debug, Clone, Args)]
#[command(
    about = "Manage your own prompt templates",
    long_about = "Prompt templates are YAML files in the templates directory. Each one becomes a \
                  command of its own: `gpterminal <name> <input>`. Without a subcommand, list them.",
    after_help = examples(&[
        "gpterminal template create explain",
        "gpterminal template list",
        "gpterminal explain recursion",
        "gpterminal template run explain --var-audience beginners recursion",
    ])
)]
pub struct TemplateArgs {
    #[command(subcommand)]
    pub command: Option<TemplateCommand>,
}

// `run` is not among these: its subcommands are the templates themselves,
// which only `run_command` can list. (Not a doc comment: clap would take it
// for the description of `template`.)
#[derive(Debug, Clone, Subcommand)]
pub enum TemplateCommand {
    /// List the templates
    #[command(after_help = examples(&["gpterminal template list"]))]
    List,
    /// Write a starter template to edit
    #[command(after_help = examples(&["gpterminal template create explain"]))]
    Create(CreateArgs),
}

#[derive(Debug, Clone, Args)]
pub struct CreateArgs {
    /// Name of the template and of the command it becomes (letters, digits, `.`, `_`, `-`)
    pub name: String,
}

/// The command that holds `run`.
pub const TEMPLATE: &str = "template";
/// The command whose subcommands are the templates.
pub const RUN: &str = "run";

/// `template run <name> ...`: every usable template under its name, also
/// those a built-in command hides at the top level. A name no template has
/// is accepted as a subcommand of its own, so that the caller can say what
/// is wrong with it (a file of that name may have been skipped).
pub fn run_command(templates: &Templates) -> clap::Command {
    clap::Command::new(RUN)
        .about("Run a template by name, also one a built-in command hides")
        .long_about(
            "Run a template by name. This also reaches a template that shares its name with a \
             built-in command. What follows the name is the template's own command line: its \
             input and one --var-<name> option per variable \
             (`gpterminal template run <name> --help` lists them).",
        )
        .after_help(examples(&[
            "gpterminal template run explain recursion",
            "gpterminal template run explain --var-audience beginners recursion",
        ]))
        .subcommand_value_name("NAME")
        .subcommand_help_heading("Templates")
        .subcommand_required(true)
        .allow_external_subcommands(true)
        // A template may be named `help`; its own `--help` is still there.
        .disable_help_subcommand(true)
        .subcommands(
            templates
                .usable
                .iter()
                .map(|template| invocation(template, &format!("gpterminal {TEMPLATE} {RUN}"))),
        )
}

/// The template `matches` asks to run through `template run`, by name. The
/// name may be one no template has.
pub fn run_by_name(matches: &ArgMatches) -> Option<(&str, &ArgMatches)> {
    let (_, template) = matches.subcommand().filter(|(name, _)| *name == TEMPLATE)?;
    let (_, run) = template.subcommand().filter(|(name, _)| *name == RUN)?;
    run.subcommand()
}

/// One run of a template, however it was asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateRun {
    pub template: Template,
    /// The input words; 3.x joined them with single spaces.
    pub input: Vec<String>,
    /// Variables given on the command line, by name. They replace the
    /// template's defaults.
    pub variables: BTreeMap<String, String>,
}

impl TemplateRun {
    pub fn input(&self) -> String {
        super::joined(&self.input)
    }

    /// Reads the matches of the command [`invocation`] built for `template`.
    pub fn from_matches(template: Template, matches: &ArgMatches) -> TemplateRun {
        let input = matches
            .get_many::<String>(INPUT)
            .map(|words| words.cloned().collect())
            .unwrap_or_default();
        let variables = template
            .variables
            .keys()
            .filter_map(|name| {
                let value = matches
                    .try_get_one::<String>(&variable_id(name))
                    .ok()
                    .flatten()?;
                Some((name.clone(), value.clone()))
            })
            .collect();
        TemplateRun {
            template,
            input,
            variables,
        }
    }
}

/// Whether `name` is taken by a built-in command or one of its aliases.
/// `help` is clap's own and exists only once the tree is built.
pub fn is_builtin(tree: &clap::Command, name: &str) -> bool {
    name == "help" || tree.find_subcommand(name).is_some()
}

/// The templates that are commands of their own: those whose name no
/// built-in command of `tree` has. The others stay reachable through
/// `template run`.
pub fn callable_by_name<'t>(
    tree: &clap::Command,
    templates: &'t Templates,
) -> impl Iterator<Item = &'t Template> {
    templates
        .usable
        .iter()
        .filter(move |template| !is_builtin(tree, &template.name))
}

const INPUT: &str = "input";

fn variable_id(name: &str) -> String {
    format!("var-{name}")
}

/// The command line of one template: `<name> [--var-<variable> <value>]...
/// [INPUT]...`. `parent` is the command line it is grafted under, for the
/// example in its help.
pub fn invocation(template: &Template, parent: &str) -> clap::Command {
    let mut command = clap::Command::new(template.name.clone())
        .about(template.description.clone())
        .after_help(examples(&[&format!(
            "{parent} {} \"your input\"",
            template.name
        )]))
        .arg(
            Arg::new(INPUT)
                .value_name("INPUT")
                .help(match template.input_mode.reads_stdin() {
                    true => "What to give the template; piped input is added to it",
                    false => "What to give the template",
                })
                .action(ArgAction::Append)
                .num_args(1..),
        );
    for (name, default) in &template.variables {
        // A variable whose name cannot be an option (it holds a space, say)
        // keeps its default; the template still runs.
        if !is_option_name(name) {
            continue;
        }
        // Help is written to the terminal as clap renders it, and the
        // default is whatever the file holds: line breaks and escape
        // sequences in it must not get there.
        let default = single_spaced(default);
        command = command.arg(
            Arg::new(variable_id(name))
                .long(variable_id(name))
                .value_name("VALUE")
                .help(format!("Value of {{{{{name}}}}} [default: {default}]"))
                .action(ArgAction::Set),
        );
    }
    command
}

fn is_option_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}
