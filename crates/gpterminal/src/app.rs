//! The top level: from the argument list to an exit status.
//!
//! The command line is read in up to two passes. The first knows the
//! built-in commands only, which is all most invocations need. When it ends
//! in help or in a command name it does not know, the user's templates are
//! loaded and grafted onto the tree, as commands of their own and under
//! `template run`, and the line is read again: that is how a template runs,
//! how templates show up in help, and how a typo is compared with their
//! names too. The templates directory is not read on any other path.
//!
//! Before any of that, a program started as `gptsh` or as a login shell is
//! the shell and reads its arguments itself.

use std::ffi::{OsStr, OsString};
use std::io;
use std::process::ExitCode;
use std::sync::Arc;

use clap::error::ErrorKind;
use clap::{CommandFactory as _, FromArgMatches as _};
use gpterminal_core::error::exit;
use gpterminal_core::settings::ThemeMode;
use gpterminal_core::{Env, Failure, Paths, ProcessEnv, Redactor, integration};
use gpterminal_ui::components::Status;
use gpterminal_ui::{ColorChoice, Dismissed, Term};

use crate::cli::template::{self, TemplateRun, callable_by_name};
use crate::cli::{self, Cli, Command, Configured, GlobalArgs, Standalone, help, literal};
use crate::context::{Ctx, load_settings};
use crate::interrupt::{self, Interrupts};
use crate::templates::Templates;
use crate::{commands, overview, report, usage_error};

/// The exit status of a process whose output pipe was closed by its reader,
/// as a shell reports it (128 + SIGPIPE).
const BROKEN_PIPE: u8 = 141;

/// What a command line asks for.
#[derive(Debug)]
pub enum Parsed {
    Run(Box<Invocation>),
    /// Help or the version, rendered by clap, for standard output.
    Print(clap::Error),
    /// The command line cannot be used.
    Usage(Failure),
}

#[derive(Debug)]
pub struct Invocation {
    pub globals: GlobalArgs,
    pub action: Action,
}

#[derive(Debug)]
pub enum Action {
    /// Runs without reading the settings.
    Standalone(Standalone),
    /// Runs on the loaded settings.
    Configured(Task),
}

#[derive(Debug)]
pub enum Task {
    /// No command was given.
    Overview,
    Command(Configured),
    /// A template was called by its name.
    Template(TemplateRun),
}

/// Runs the program for `args` (program name first).
pub fn run(args: Vec<OsString>) -> ExitCode {
    let env: Arc<dyn Env> = Arc::new(ProcessEnv);
    // As a shell the program takes bash's arguments, none of which is a
    // command of ours, and other programs start it expecting exactly a
    // shell: nothing below may run first.
    if args
        .first()
        .is_some_and(|program| gpterminal_shell::invoked_as_shell(program))
    {
        return match commands::shell::run_as_shell(&args) {
            Ok(status) => status,
            Err(error) => {
                let term = Term::detect(env.as_ref(), ColorChoice::Auto, ThemeMode::Auto);
                conclude(&term, &Redactor::new(), Err(error))
            }
        };
    }
    // For the answers given before clap has told what `--color` says.
    let early_color = literal::color_option(&args)
        .and_then(OsStr::to_str)
        .and_then(ColorChoice::parse)
        .unwrap_or(ColorChoice::Auto);
    match parse(args, env.as_ref()) {
        Parsed::Run(invocation) => execute(env, *invocation),
        Parsed::Print(text) => {
            let term = Term::detect(env.as_ref(), early_color, ThemeMode::Auto);
            let shown = show_clap_text(&term, &text).map(|()| ExitCode::SUCCESS);
            conclude(&term, &Redactor::new(), shown.map_err(Into::into))
        }
        Parsed::Usage(failure) => {
            let term = Term::detect(env.as_ref(), early_color, ThemeMode::Auto);
            report::print(&term, &Redactor::new(), &failure);
            ExitCode::from(failure.exit_code())
        }
    }
}

/// Reads a command line.
pub fn parse(args: Vec<OsString>, env: &dyn Env) -> Parsed {
    let mut tree = cli::reading(Cli::command());
    let args = literal::protect(&tree, args);
    let error = match tree.try_get_matches_from_mut(&args) {
        Ok(matches) => return invocation(&tree, &matches),
        Err(error) => error,
    };
    match error.kind() {
        ErrorKind::DisplayVersion => Parsed::Print(error),
        ErrorKind::DisplayHelp
        | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
        | ErrorKind::InvalidSubcommand => parse_with_templates(&args, env),
        _ => Parsed::Usage(usage_error::failure_of(&tree, &error)),
    }
}

fn invocation(tree: &clap::Command, matches: &clap::ArgMatches) -> Parsed {
    let Cli {
        mut globals,
        command,
    } = match Cli::from_arg_matches(matches) {
        Ok(cli) => cli,
        Err(error) => return Parsed::Usage(usage_error::failure_of(tree, &error)),
    };
    let action = match command {
        None => Action::Configured(Task::Overview),
        Some(Command::Standalone(command)) => Action::Standalone(command),
        Some(Command::Configured(command)) => {
            if command.has_its_own_model() {
                // clap reports a `--model` anywhere on such a line as the
                // global option too. It names an image or speech model
                // there and must not become the chat model.
                globals.model = None;
            }
            Action::Configured(Task::Command(command))
        }
    };
    Parsed::Run(Box::new(Invocation { globals, action }))
}

fn parse_with_templates(args: &[OsString], env: &dyn Env) -> Parsed {
    let templates = templates_of(env);
    let declared = tree_with(&templates);
    let mut tree = cli::reading(declared.clone());
    let error = match tree.try_get_matches_from_mut(args) {
        Ok(matches) => {
            let called = match called_template(&matches, &templates) {
                Some(Ok(run)) => run,
                Some(Err(failure)) => return Parsed::Usage(failure),
                None => return invocation(&tree, &matches),
            };
            return match GlobalArgs::from_arg_matches(&matches) {
                Ok(globals) => Parsed::Run(Box::new(Invocation {
                    globals,
                    action: Action::Configured(Task::Template(called)),
                })),
                Err(error) => Parsed::Usage(usage_error::failure_of(&tree, &error)),
            };
        }
        Err(error) => error,
    };
    match error.kind() {
        ErrorKind::DisplayHelp
        | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
        | ErrorKind::DisplayVersion => Parsed::Print(as_declared(declared, args, error)),
        _ => {
            // A template file that could not be loaded is not a command; say
            // why instead of "unknown command".
            let broken = usage_error::unknown_top_level_command(&error).and_then(|name| {
                let file = templates.skipped_file_of(&name)?;
                Some(commands::template::unusable(file, &name))
            });
            Parsed::Usage(broken.unwrap_or_else(|| usage_error::failure_of(&tree, &error)))
        }
    }
}

/// The template a line runs, by its own name or through `template run`,
/// with the input and variables the line gives it. A name `template run`
/// has no template for is the error to report.
fn called_template(
    matches: &clap::ArgMatches,
    templates: &Templates,
) -> Option<Result<TemplateRun, Failure>> {
    if let Some((name, given)) = template::run_by_name(matches) {
        return Some(match templates.find(name) {
            Some(template) => Ok(TemplateRun::from_matches(template.clone(), given)),
            None => Err(commands::template::unknown_template(templates, name)),
        });
    }
    let (name, given) = matches.subcommand()?;
    let template =
        callable_by_name(&Cli::command(), templates).find(|template| template.name == name)?;
    Some(Ok(TemplateRun::from_matches(template.clone(), given)))
}

/// Help as the declared tree renders it; the tree that reads command lines
/// would print `[=<BOOL>]` beside every switch. The declared tree has to
/// read the line again to find the command help was asked for; where it
/// cannot (a switch before `--help` carries a value) the rendering at hand
/// is shown.
fn as_declared(declared: clap::Command, args: &[OsString], rendered: clap::Error) -> clap::Error {
    match declared.try_get_matches_from(args) {
        Err(plain) if plain.kind() == rendered.kind() => plain,
        _ => rendered,
    }
}

/// The user's templates, or none when they cannot be read: a broken
/// templates directory must not take help and error messages down with it.
/// `template list` is where such a directory is reported.
fn templates_of(env: &dyn Env) -> Templates {
    Paths::resolve(env)
        .ok()
        .and_then(|paths| Templates::load(&paths.templates_dir()).ok())
        .unwrap_or_default()
}

/// The whole command tree: the built-in commands, each template as a command
/// of its own (where no built-in command has the name) and under `template
/// run`, and the top-level help that lists them. Help, the completion
/// scripts and the completion shim are made from it.
pub fn tree_with(templates: &Templates) -> clap::Command {
    let tree = Cli::command();
    let groups = overview::groups(&tree, templates);
    let own: Vec<clap::Command> = callable_by_name(&tree, templates)
        .map(|template| template::invocation(template, integration::BINARY))
        .collect();
    tree.help_template(help::root_template())
        .before_help(help::commands_block(&groups))
        .after_help(help::root_footer())
        .subcommands(own)
        .mut_subcommands(|command| {
            if command.get_name() == template::TEMPLATE {
                command.subcommand(template::run_command(templates))
            } else {
                command
            }
        })
}

/// Prints what clap rendered for `--help` or `--version`: with its bold
/// headings on a terminal, as plain text anywhere else.
fn show_clap_text(term: &Term, rendered: &clap::Error) -> io::Result<()> {
    let text = rendered.render();
    let caps = term.out().caps();
    let text = if caps.tty || caps.color.has_color() {
        text.ansi().to_string()
    } else {
        text.to_string()
    };
    term.out().raw_bytes(text.as_bytes())
}

fn execute(env: Arc<dyn Env>, invocation: Invocation) -> ExitCode {
    let Invocation { globals, action } = invocation;
    let color = ColorChoice::from(globals.color);
    let task = match action {
        Action::Standalone(command) => {
            let term = Term::detect(env.as_ref(), color, ThemeMode::Auto);
            let outcome = standalone(&term, env.as_ref(), &globals, &command);
            return conclude(&term, &Redactor::new(), outcome);
        }
        Action::Configured(task) => task,
    };

    let loaded = match load_settings(env.as_ref(), &globals.overrides()) {
        Ok(loaded) => loaded,
        Err(failure) => {
            let term = Term::detect(env.as_ref(), color, ThemeMode::Auto);
            report::print(&term, &Redactor::new(), &failure);
            return ExitCode::from(failure.exit_code());
        }
    };
    let term = Term::detect(env.as_ref(), color, loaded.settings.theme());
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let failure = Failure::new("cannot start the async runtime").with_source(error);
            report::print(&term, &Redactor::new(), &failure);
            return ExitCode::from(failure.exit_code());
        }
    };

    let interrupts = Interrupts::new();
    let ctx = Ctx::new(loaded, env, term.clone(), interrupts.clone());
    let outcome = runtime.block_on(async {
        let watcher = tokio::spawn(interrupt::watch(interrupts.clone(), term.clone()));
        let outcome = match &task {
            Task::Overview => overview::run(&ctx, &Cli::command()).await,
            Task::Command(command) => commands::dispatch(&ctx, command).await,
            Task::Template(run) => commands::template::run_template(&ctx, run).await,
        };
        watcher.abort();
        outcome
    });
    // The command is done; nothing it left on a blocking thread (a system
    // probe, say) is worth waiting for.
    runtime.shutdown_background();
    // No child outlives the process. A command that ended in order has
    // stopped its own; one that returned early, on an error or a signal,
    // may have left an MCP server or a command behind, and the runtime that
    // would stop them as it lets go of their tasks is not waited for.
    gpterminal_exec::kill_all();

    for notice in ctx.usage.take_notices() {
        let _ = term.err().show(&Status::caution(notice.to_string()));
    }
    if let Some(signal) = interrupts.stopped_by() {
        // Whatever the command returned while winding down, the process
        // ends the way the signal asked.
        return ExitCode::from(u8::try_from(signal.shell_code()).unwrap_or(exit::FAILURE));
    }
    conclude(&term, &ctx.redactor, outcome)
}

fn standalone(
    term: &Term,
    env: &dyn Env,
    globals: &GlobalArgs,
    command: &Standalone,
) -> anyhow::Result<ExitCode> {
    match command {
        Standalone::Version => commands::version::run(term),
        Standalone::Init(args) => commands::init::run(term, args),
        Standalone::Completion(args) => {
            commands::completion::run(term, &tree_with(&templates_of(env)), args)
        }
        Standalone::Complete(args) => {
            commands::complete::run(term, tree_with(&templates_of(env)), args, true)
        }
        Standalone::CompleteNoDesc(args) => {
            commands::complete::run(term, tree_with(&templates_of(env)), args, false)
        }
        Standalone::Shell(args) => commands::shell::run(globals, args),
    }
}

/// The exit status for what a command returned, after showing its error
/// with `redactor` masking what it holds.
fn conclude(term: &Term, redactor: &Redactor, outcome: anyhow::Result<ExitCode>) -> ExitCode {
    let error = match outcome {
        Ok(status) => return status,
        Err(error) => error,
    };
    if is_broken_pipe(&error) {
        // The reader of our output went away (`| head`): nothing is wrong
        // and there is nobody left to tell.
        return ExitCode::from(BROKEN_PIPE);
    }
    // Backing out of a prompt is the user's own doing, and the prompt has
    // left a line saying so; an interruption needs no explanation either.
    let already_said = dismissed_at_a_prompt(&error);
    let failure = report::failure_of(error);
    if !already_said && failure.exit_code() != exit::INTERRUPTED {
        report::print(term, redactor, &failure);
    }
    ExitCode::from(failure.exit_code())
}

fn dismissed_at_a_prompt(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<Dismissed>(),
            Some(Dismissed::Escaped | Dismissed::Interrupted)
        )
    })
}

fn is_broken_pipe(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<io::Error>()
            .is_some_and(|error| error.kind() == io::ErrorKind::BrokenPipe)
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use anyhow::Context as _;
    use gpterminal_core::MapEnv;
    use gpterminal_core::paths::CONFIG_DIR_VAR;
    use tempfile::TempDir;

    use super::*;

    /// A state directory holding the template `explain` and one named after
    /// a built-in command.
    fn state() -> (TempDir, MapEnv) {
        let home = tempfile::tempdir().expect("tempdir");
        let templates = home.path().join("templates");
        std::fs::create_dir_all(&templates).expect("mkdir");
        std::fs::write(
            templates.join("explain.yaml"),
            "description: Explain simply\nvariables:\n  audience: developers\n  tone: dry\n",
        )
        .expect("write");
        std::fs::write(templates.join("chat.yaml"), "description: Not the chat\n").expect("write");
        let env = MapEnv::new().with(CONFIG_DIR_VAR, home.path().to_string_lossy());
        (home, env)
    }

    fn run_of(line: &[&str], env: &MapEnv) -> Invocation {
        let args = std::iter::once("gpterminal")
            .chain(line.iter().copied())
            .map(OsString::from)
            .collect();
        match parse(args, env) {
            Parsed::Run(invocation) => *invocation,
            other => panic!("{line:?} is not something to run: {other:?}"),
        }
    }

    #[test]
    fn a_template_call_carries_its_input_its_variables_and_the_global_options() {
        let (_home, env) = state();
        let invocation = run_of(
            &[
                "explain",
                "--var-audience",
                "beginners",
                "how",
                "tar",
                "works",
                "--model",
                "m1",
            ],
            &env,
        );
        assert_eq!(invocation.globals.model.as_deref(), Some("m1"));
        let Action::Configured(Task::Template(run)) = invocation.action else {
            panic!("not a template run: {:?}", invocation.action);
        };
        assert_eq!(run.template.name, "explain");
        assert_eq!(run.input(), "how tar works");
        assert_eq!(
            run.variables,
            BTreeMap::from([("audience".to_string(), "beginners".to_string())])
        );
    }

    fn parsed(line: &[&str], env: &MapEnv) -> Parsed {
        let args = std::iter::once("gpterminal")
            .chain(line.iter().copied())
            .map(OsString::from)
            .collect();
        parse(args, env)
    }

    fn template_run_of(line: &[&str], env: &MapEnv) -> (GlobalArgs, TemplateRun) {
        let invocation = run_of(line, env);
        match invocation.action {
            Action::Configured(Task::Template(run)) => (invocation.globals, run),
            other => panic!("{line:?} is not a template run: {other:?}"),
        }
    }

    fn usage_failure_of(line: &[&str], env: &MapEnv) -> Failure {
        match parsed(line, env) {
            Parsed::Usage(failure) => failure,
            other => panic!("{line:?} is not a usage failure: {other:?}"),
        }
    }

    #[test]
    fn template_run_reads_the_line_as_the_templates_own_command_does() {
        let (_home, env) = state();
        let (_, dashed) = template_run_of(
            &["template", "run", "explain", "--", "-v", "means", "what"],
            &env,
        );
        assert_eq!(dashed.input(), "-v means what");

        let (globals, run) = template_run_of(
            &[
                "template",
                "run",
                "explain",
                "hi",
                "--model",
                "m1",
                "--var-tone",
                "warm",
            ],
            &env,
        );
        assert_eq!(globals.model.as_deref(), Some("m1"));
        assert_eq!(run.input(), "hi");
        assert_eq!(
            run.variables,
            BTreeMap::from([("tone".to_string(), "warm".to_string())])
        );

        let (globals, _) = template_run_of(
            &["template", "--provider", "gemini", "run", "explain", "hi"],
            &env,
        );
        assert_eq!(globals.provider.as_deref(), Some("gemini"));

        // The one way to a template that a built-in command hides.
        let (_, hidden) = template_run_of(&["template", "run", "chat", "hello"], &env);
        assert_eq!(hidden.template.name, "chat");
        assert_eq!(hidden.input(), "hello");
    }

    #[test]
    fn template_run_says_what_is_wrong_with_the_name_or_the_words_after_it() {
        let (home, env) = state();
        std::fs::write(
            home.path().join("templates/broken.yaml"),
            "name: [unclosed\n",
        )
        .expect("write");

        let unknown = usage_failure_of(&["template", "run", "nosuch", "x", "--model", "m"], &env);
        assert_eq!(unknown.message(), "no template is named nosuch");
        assert_eq!(
            unknown.hint(),
            Some("`gpterminal template list` shows the templates")
        );
        assert_eq!(unknown.exit_code(), exit::USAGE);
        let typo = usage_failure_of(&["template", "run", "explian"], &env);
        assert_eq!(
            typo.hint(),
            Some("did you mean `explain`? `gpterminal template list` shows the templates")
        );

        let skipped = usage_failure_of(&["template", "run", "broken"], &env);
        assert!(
            skipped
                .message()
                .starts_with("the template broken cannot be used: "),
            "{}",
            skipped.message()
        );

        let nameless = usage_failure_of(&["template", "run"], &env);
        assert_eq!(
            nameless.message(),
            "missing <NAME> for `gpterminal template run`"
        );

        // The advice is a line that works: `--` is read by the same parser.
        let dash = usage_failure_of(&["template", "run", "explain", "--verbose", "x"], &env);
        assert_eq!(
            dash.hint(),
            Some(
                "put `--` before text that starts with a dash: `gpterminal template run explain -- --verbose ...`"
            )
        );
        let (_, advised) = template_run_of(
            &["template", "run", "explain", "--", "--verbose", "x"],
            &env,
        );
        assert_eq!(advised.input(), "--verbose x");
    }

    #[test]
    fn help_is_rendered_from_the_tree_as_declared() {
        let (_home, env) = state();
        let help_of = |line: &[&str]| match parsed(line, &env) {
            Parsed::Print(text) => text.render().to_string(),
            other => panic!("{line:?} does not print: {other:?}"),
        };
        let vibe = help_of(&["vibe", "--help"]);
        assert!(vibe.contains("-y, --yes\n"), "{vibe}");
        assert!(!vibe.contains("BOOL"), "{vibe}");
        assert_eq!(help_of(&["help", "vibe"]), vibe);

        // Help that only the reading tree can reach is still help.
        let after_a_value = help_of(&["vibe", "--yes=false", "--help"]);
        assert!(after_a_value.contains("Usage: gpterminal vibe"));

        let run = help_of(&["template", "run", "--help"]);
        assert!(
            run.contains("Usage: gpterminal template run [OPTIONS] <NAME>"),
            "{run}"
        );
        assert!(run.contains("\nTemplates:\n  chat "), "{run}");
        let own = help_of(&["template", "run", "explain", "--help"]);
        assert!(
            own.contains("Usage: gpterminal template run explain [OPTIONS] [INPUT]..."),
            "{own}"
        );
        assert!(own.contains("gpterminal template run explain \"your input\""));
    }

    #[test]
    fn a_mistyped_command_is_compared_with_commands_aliases_and_templates() {
        let (_home, env) = state();
        for (typed, meant) in [("fxi", "fix"), ("rnu", "run"), ("explian", "explain")] {
            let failure = usage_failure_of(&[typed], &env);
            assert_eq!(
                failure.hint(),
                Some(
                    format!("did you mean `{meant}`? `gpterminal --help` lists the commands")
                        .as_str()
                ),
                "{typed}"
            );
        }
        let within = usage_failure_of(&["config", "gte", "model"], &env);
        assert_eq!(
            within.hint(),
            Some("did you mean `get`? `gpterminal config --help` lists the commands")
        );
    }

    #[test]
    fn a_built_in_command_is_never_replaced_by_a_template() {
        let (_home, env) = state();
        let invocation = run_of(&["chat", "hello"], &env);
        assert!(matches!(
            invocation.action,
            Action::Configured(Task::Command(Configured::Chat(_)))
        ));
        // Even on the pass that knows the templates.
        let tree = tree_with(&templates_of(&env));
        let chat = tree.find_subcommand("chat").expect("chat");
        assert_eq!(
            chat.get_about().map(ToString::to_string).as_deref(),
            Some("Open a chat, or ask one question")
        );
        assert!(tree.find_subcommand("explain").is_some());
    }

    #[test]
    fn the_model_of_an_image_or_speech_command_is_not_the_chat_model() {
        let env = MapEnv::new().with(CONFIG_DIR_VAR, "unused");
        for line in [
            &["imagine", "--model", "gpt-image-1", "a", "cat"][..],
            &["--model", "gpt-image-1", "imagine", "a", "cat"],
            &["s2t", "talk.wav", "--model", "gpt-transcribe"],
            &["t2s", "--model", "tts-x", "hello"],
        ] {
            let invocation = run_of(line, &env);
            assert_eq!(invocation.globals.model, None, "{line:?}");
        }
        let code = run_of(&["code", "--model", "gpt-x"], &env);
        assert_eq!(code.globals.model.as_deref(), Some("gpt-x"));
    }

    #[test]
    fn help_and_version_are_text_and_mistakes_are_usage_failures() {
        let (_home, env) = state();
        let parsed = |line: &[&str]| {
            parse(
                std::iter::once("gpterminal")
                    .chain(line.iter().copied())
                    .map(OsString::from)
                    .collect(),
                &env,
            )
        };
        for line in [
            &["--help"][..],
            &["-V"],
            &["help", "explain"],
            &["chat", "-h"],
        ] {
            assert!(matches!(parsed(line), Parsed::Print(_)), "{line:?}");
        }
        for line in [&["nope"][..], &["chat", "--nope"], &["config", "nope"]] {
            match parsed(line) {
                Parsed::Usage(failure) => assert_eq!(failure.exit_code(), exit::USAGE, "{line:?}"),
                other => panic!("{line:?}: {other:?}"),
            }
        }
        assert!(matches!(
            parsed(&[]),
            Parsed::Run(invocation) if matches!(invocation.action, Action::Configured(Task::Overview))
        ));
    }

    #[test]
    fn a_closed_output_pipe_is_recognised_under_any_context() {
        let closed = io::Error::from(io::ErrorKind::BrokenPipe);
        let wrapped: anyhow::Result<()> = Err(closed).context("printing the list");
        assert!(is_broken_pipe(&wrapped.unwrap_err()));
        let other: anyhow::Error = io::Error::other("disk full").into();
        assert!(!is_broken_pipe(&other));
    }

    #[test]
    fn only_what_the_user_did_at_a_prompt_goes_without_an_error_block() {
        let quiet = |dismissed: Dismissed| {
            let error: anyhow::Result<()> = Err(dismissed).context("reading the key");
            dismissed_at_a_prompt(&error.unwrap_err())
        };
        assert!(quiet(Dismissed::Escaped));
        assert!(quiet(Dismissed::Interrupted));
        // These need saying: the user did nothing, the terminal was missing.
        assert!(!quiet(Dismissed::NoTerminal));
        assert!(!quiet(Dismissed::EndOfInput));
        assert!(!quiet(Dismissed::DumbTerminal));
    }
}
