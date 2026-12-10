use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use gpterminal_core::settings::{Overrides, ThemeMode};
use gpterminal_core::{Env, Failure, ProcessEnv};
use gpterminal_shell::install::{self, InstallError, System};
use gpterminal_shell::{Options, Source, assist};
use gpterminal_ui::{ColorChoice, Term};

use crate::cli::GlobalArgs;
use crate::cli::shell::{ShellAction, ShellArgs};

/// `gpterminal shell`. Runs before any settings are read and outside the
/// async runtime: with `-c`, a script or piped input the shell must behave
/// like any other shell and start as fast as one.
pub fn run(globals: &GlobalArgs, args: &ShellArgs) -> anyhow::Result<ExitCode> {
    let Some(action) = args.action else {
        let (overrides, color) = (globals.overrides(), ColorChoice::from(globals.color));
        let status = gpterminal_shell::run(options(args), move |session| {
            assist::extensions(session, Arc::new(ProcessEnv), overrides, color)
        });
        return Ok(ExitCode::from(status));
    };
    let env: Arc<dyn Env> = Arc::new(ProcessEnv);
    let term = Term::detect(
        env.as_ref(),
        ColorChoice::from(globals.color),
        ThemeMode::Auto,
    );
    let status = match action {
        ShellAction::Install => on_this_machine(env, |system| install::install(system, &term)),
        ShellAction::Uninstall => on_this_machine(env, |system| install::uninstall(system, &term)),
        ShellAction::Status => on_this_machine(env, |system| install::status(system, &term)),
    }
    .map_err(Failure::from)?;
    Ok(ExitCode::from(status))
}

fn on_this_machine(
    env: Arc<dyn Env>,
    action: impl FnOnce(&System) -> Result<u8, InstallError>,
) -> Result<u8, InstallError> {
    action(&System::of_this_machine(env)?)
}

/// What the options of `gpterminal shell` ask of the shell. After `-c` the
/// words that follow are the name the command string runs under and its
/// arguments; without it they are a script and its arguments.
fn options(args: &ShellArgs) -> Options {
    let mut words = args.args.iter();
    let mut text = || words.next().map(|word| word.to_string_lossy().into_owned());
    let source = match &args.command {
        Some(command) => Source::Command {
            text: command.clone(),
            name: text(),
            args: std::iter::from_fn(text).collect(),
        },
        None => match args.args.split_first() {
            Some((script, rest)) => Source::Script {
                path: PathBuf::from(script),
                args: rest
                    .iter()
                    .map(|word| word.to_string_lossy().into_owned())
                    .collect(),
            },
            None => Source::default(),
        },
    };
    Options {
        login: args.login,
        norc: args.norc,
        noprofile: args.noprofile,
        source,
        ..Options::default()
    }
}

/// The program started as the shell: under the name `gptsh`, or the way a
/// login shell is started (`gpterminal_shell::invoked_as_shell`). `args` is
/// the whole argument list, program name first, and holds bash's options: a
/// leading `-` in the program name asks for a login shell. There are no
/// global options then: colour is decided from the terminal.
pub fn run_as_shell(args: &[OsString]) -> anyhow::Result<ExitCode> {
    let status = gpterminal_shell::run_as_gptsh(args.iter().cloned(), |session| {
        assist::extensions(
            session,
            Arc::new(ProcessEnv),
            Overrides::default(),
            ColorChoice::Auto,
        )
    });
    Ok(ExitCode::from(status))
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;

    use super::*;
    use crate::cli::{Cli, Command, Standalone};

    fn shell_options(line: &[&str]) -> Options {
        let cli = Cli::try_parse_from(line).expect("a shell command line");
        match cli.command {
            Some(Command::Standalone(Standalone::Shell(args))) => options(&args),
            other => panic!("{line:?} is not the shell: {other:?}"),
        }
    }

    fn strings(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_owned()).collect()
    }

    #[test]
    fn without_arguments_the_shell_reads_standard_input() {
        let options = shell_options(&["gpterminal", "shell"]);
        assert_eq!(options, Options::default());
    }

    #[test]
    fn a_command_string_takes_its_name_and_arguments() {
        let options = shell_options(&["gpterminal", "shell", "-c", "echo $0 $1", "name", "one"]);
        assert_eq!(
            options.source,
            Source::Command {
                text: String::from("echo $0 $1"),
                name: Some(String::from("name")),
                args: strings(&["one"]),
            }
        );
    }

    #[test]
    fn a_script_keeps_its_own_options() {
        let options = shell_options(&["gpterminal", "shell", "--login", "deploy.sh", "-x", "prod"]);
        assert!(options.login);
        assert_eq!(
            options.source,
            Source::Script {
                path: PathBuf::from("deploy.sh"),
                args: strings(&["-x", "prod"]),
            }
        );
    }

    #[test]
    fn the_startup_file_switches_are_passed_on() {
        let options = shell_options(&["gpterminal", "shell", "--norc", "--noprofile"]);
        assert!(options.norc && options.noprofile && !options.login);
    }
}
