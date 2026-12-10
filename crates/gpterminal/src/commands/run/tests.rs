use std::process::ExitCode;
use std::time::Duration;

use gpterminal_exec::Exit;

use super::executor;

// The tests in `workflow` stand on a bench that hands every command to `sh`
// and classifies it with the POSIX policy. On Windows the interpreter is
// PowerShell or cmd whatever `$SHELL` says, and neither the commands nor the
// verdicts those tests state hold there.
#[cfg(unix)]
mod workflow;

/// `ExitCode` cannot be compared.
fn shown(code: ExitCode) -> String {
    format!("{code:?}")
}

#[test]
fn an_ending_is_worth_a_line_unless_it_was_success_or_the_users_own_interrupt() {
    let ended = |code, signal| Exit {
        code,
        signal,
        timed_out: false,
    };
    assert_eq!(executor::ending(ended(Some(0), None), None), None);
    assert_eq!(executor::ending(ended(None, Some(2)), None), None);
    assert_eq!(
        executor::ending(ended(Some(3), None), None).as_deref(),
        Some("exit status 3")
    );
    assert_eq!(
        executor::ending(ended(None, Some(9)), None).as_deref(),
        Some("ended by signal 9")
    );
    assert_eq!(
        shown(executor::exit_code(ended(None, Some(9)))),
        shown(ExitCode::from(137))
    );
    assert_eq!(
        shown(executor::exit_code(ended(Some(300), None))),
        shown(ExitCode::from(1))
    );
}

#[test]
fn a_run_stopped_at_the_time_limit_says_what_the_limit_was_and_how_to_change_it() {
    let timed_out = Exit {
        code: None,
        signal: Some(9),
        timed_out: true,
    };
    assert_eq!(
        executor::ending(timed_out, Some(Duration::from_secs(120))).as_deref(),
        Some(
            "stopped at the time limit of 120s; `gpterminal config set command_timeout <seconds>` \
             changes it"
        )
    );
    assert_eq!(
        shown(executor::exit_code(timed_out)),
        shown(ExitCode::from(124))
    );
}
