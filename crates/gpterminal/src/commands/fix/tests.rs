use gpterminal_core::MapEnv;
use gpterminal_core::settings::ThemeMode;
use gpterminal_ui::components::{Look, Render as _};
use gpterminal_ui::{Caps, ColorLevel};

use super::*;

// These run their commands through `sh`: see `run/tests.rs`.
#[cfg(unix)]
mod workflow;

fn failed(command: &str, exit_status: Option<i32>) -> LastCommand {
    LastCommand {
        command: command.to_owned(),
        exit_status,
        source: Source::Integration,
    }
}

/// What `fix` finds in a bash with `vars` set by the shell and `history` as
/// the history file.
fn found(vars: &[(&str, &str)], history: Option<&str>) -> Result<Found, HistoryError> {
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("history");
    let mut env = MapEnv::new().with("HISTFILE", file.to_string_lossy());
    for (name, value) in vars {
        env = env.with(*name, *value);
    }
    if let Some(history) = history {
        std::fs::write(&file, history).unwrap();
    }
    let found = last_command(&Paths::at(home.path()), &env, || "bash".to_owned());
    // The file's place differs per run; the tests compare the rest.
    found.map(|found| match found {
        Found::Failed(mut last) => {
            last.source = match last.source {
                Source::AssumedFromHistory(_) => Source::AssumedFromHistory(PathBuf::from("H")),
                Source::History { shell, .. } => Source::History {
                    file: PathBuf::from("H"),
                    shell,
                },
                Source::Integration => Source::Integration,
            };
            Found::Failed(last)
        }
        nothing => nothing,
    })
}

#[test]
fn the_shell_integration_names_the_failed_command_and_its_status() {
    let handed = found(
        &[(LAST_COMMAND_VAR, " gti status "), (LAST_STATUS_VAR, "127")],
        Some("ls\n"),
    );
    assert_eq!(
        handed.unwrap(),
        Found::Failed(failed("gti status", Some(127)))
    );
}

#[test]
fn a_last_command_that_succeeded_or_was_our_own_is_not_repaired() {
    let succeeded = found(
        &[(LAST_COMMAND_VAR, "ls"), (LAST_STATUS_VAR, "0")],
        Some("make\n"),
    );
    assert_eq!(
        succeeded.unwrap(),
        Found::NothingToRepair("the last command succeeded; there is nothing to repair".into())
    );
    // zsh hands over `fuck` itself when it is run twice in a row.
    let own = found(&[(LAST_COMMAND_VAR, "fuck"), (LAST_STATUS_VAR, "1")], None);
    assert!(matches!(own.unwrap(), Found::NothingToRepair(_)));
}

#[test]
fn the_history_file_stands_in_and_the_source_says_how_sure_that_is() {
    // bash reports a failure without its command line when the command
    // added no history entry.
    let assumed = found(
        &[(LAST_STATUS_VAR, "2")],
        Some("ls\nmake instal\ngptdo x\n"),
    );
    assert_eq!(
        assumed.unwrap(),
        Found::Failed(LastCommand {
            command: "make instal".into(),
            exit_status: Some(2),
            source: Source::AssumedFromHistory(PathBuf::from("H")),
        })
    );
    // No integration at all: a 3.x snippet, or `gpterminal fix` typed out.
    let unaided = found(&[], Some("git comit\n"));
    assert_eq!(
        unaided.unwrap(),
        Found::Failed(LastCommand {
            command: "git comit".into(),
            exit_status: None,
            source: Source::History {
                file: PathBuf::from("H"),
                shell: "bash",
            },
        })
    );
    assert!(matches!(
        found(&[], None),
        Err(HistoryError::Missing { .. })
    ));
}

#[test]
fn the_shell_is_asked_for_only_when_its_history_has_to_be_read() {
    let home = tempfile::tempdir().unwrap();
    let env = MapEnv::new()
        .with(LAST_COMMAND_VAR, "gti status")
        .with(LAST_STATUS_VAR, "127");
    let handed = last_command(&Paths::at(home.path()), &env, || {
        panic!("the integration named the command")
    });
    assert_eq!(
        handed.unwrap(),
        Found::Failed(failed("gti status", Some(127)))
    );

    // Whatever started this process, the history read is the one of the
    // shell that was named.
    let unsupported = last_command(&Paths::at(home.path()), &MapEnv::new(), || {
        "tcsh".to_owned()
    });
    assert!(matches!(
        unsupported,
        Err(HistoryError::UnsupportedShell { shell }) if shell == "tcsh"
    ));
}

#[test]
fn the_introduction_tells_a_fact_from_an_assumption() {
    let plain = Caps::new(ColorLevel::None, false, None, false);
    let look = Look::new(&plain, ThemeMode::Auto);
    let said = |last: &LastCommand| last.introduction().render(&look).to_string();
    assert_eq!(said(&failed("x", Some(3))), "- last command, exit status 3");
    let assumed = LastCommand {
        source: Source::AssumedFromHistory(PathBuf::from("/h/.bash_history")),
        ..failed("x", Some(3))
    };
    assert_eq!(
        said(&assumed),
        "! the shell did not record which command failed (exit status 3); assuming the last \
         one in /h/.bash_history"
    );
    let unaided = LastCommand {
        source: Source::History {
            file: PathBuf::from("/h/.zsh_history"),
            shell: "zsh",
        },
        ..failed("x", None)
    };
    assert!(
        said(&unaided).starts_with(
            "- last command taken from /h/.zsh_history (exit status not known); `gpterminal init zsh`"
        ),
        "{}",
        said(&unaided)
    );
}
