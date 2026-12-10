use crossterm::event::KeyCode;
use gpterminal_exec::Decision;
use gpterminal_ui::Capture;

use super::super::*;
use super::failed;
use crate::commands::run::testing::{Bench, denied_line, exit, proposing, status, terminal};

/// Repairs `last` as a line typed in `sh`, the shell the bench runs
/// commands with.
async fn repair(bench: &Bench, last: LastCommand, yes: bool, rerun: bool) -> String {
    repair_typed_in(bench, "sh", last, yes, rerun).await
}

async fn repair_typed_in(
    bench: &Bench,
    shell: &str,
    last: LastCommand,
    yes: bool,
    rerun: bool,
) -> String {
    let code = repair_and_run(
        &bench.ctx,
        &bench.client(),
        &bench.executor(),
        last,
        shell,
        &FixArgs {
            yes,
            rerun,
            ignored: Vec::new(),
        },
    )
    .await
    .expect("the workflow ends without an error");
    status(code)
}

#[tokio::test]
async fn the_failed_command_is_never_run_again_unasked() {
    // Enter at the offer to run it again (no), `y` for the repair.
    let bench = Bench::at_terminal(&[KeyCode::Enter, KeyCode::Char('y')]);
    let (again, repaired) = (bench.scratch("ran-again"), bench.scratch("repaired"));
    bench.replies(proposing(&format!("touch {}", repaired.display())));
    let last = failed(&format!("touch {}", again.display()), Some(7));

    assert_eq!(repair(&bench, last, false, false).await, exit(0));
    assert!(!again.exists(), "3.x ran it a second time without a word");
    assert!(repaired.exists());
    let err = bench.err();
    assert!(err.contains("- last command, exit status 7"), "{err}");
    assert!(err.contains("Run it again to see the error?"), "{err}");
    let asked = bench.last_question();
    assert!(asked.contains("Failed command (exit status 7)"), "{asked}");
    assert!(!asked.contains("What it printed"), "{asked}");
}

#[tokio::test]
async fn without_a_terminal_or_with_yes_alone_it_is_not_run_again_either() {
    for (bench, yes) in [(Bench::unattended(), false), (Bench::unattended(), true)] {
        let again = bench.scratch("ran-again");
        bench.replies(proposing("true"));
        let last = failed(&format!("touch {}", again.display()), Some(1));
        let ended = repair(&bench, last, yes, false).await;
        assert_eq!(ended, if yes { exit(0) } else { exit(1) });
        assert!(!again.exists());
    }
}

#[tokio::test]
async fn rerun_shows_the_model_what_the_command_printed() {
    let bench = Bench::unattended();
    bench.replies(proposing("exit 6"));
    let last = failed("echo unknown option >&2; exit 3", Some(1));

    assert_eq!(
        repair(&bench, last, true, true).await,
        exit(6),
        "the status of the repaired command"
    );
    let err = bench.err();
    assert!(err.contains("- ran it again: exit status 3"), "{err}");
    assert_eq!(bench.out(), "", "its output was seen once already");
    let asked = bench.last_question();
    assert!(asked.contains("Failed command (exit status 3)"), "{asked}");
    assert!(asked.contains("What it printed"), "{asked}");
    assert!(asked.contains("unknown option"), "{asked}");
}

#[tokio::test]
async fn rerun_does_not_override_the_policy() {
    // Denied: never. Needs confirmation: asked, and Enter is not a yes.
    let bench = Bench::at_terminal(&[KeyCode::Enter, KeyCode::Char('n')]);
    let victim = bench.scratch("victim");
    std::fs::write(&victim, "kept").unwrap();
    bench.replies(proposing("true"));
    let last = failed(&format!("rm -rf {}", victim.display()), Some(1));
    assert_eq!(repair(&bench, last, false, true).await, exit(1));
    assert!(victim.exists());
    assert!(bench.err().contains("Run it again to see the error?"));

    let bench = Bench::unattended();
    let marker = bench.scratch("ran-again");
    let denied = denied_line(&marker);
    assert_eq!(
        bench.executor().classify(&denied).decision(),
        Decision::Denied
    );
    bench.replies(proposing("true"));
    assert_eq!(
        repair(&bench, failed(&denied, Some(1)), true, true).await,
        exit(0)
    );
    assert!(!marker.exists());
    assert!(
        bench
            .err()
            .contains("! not run again: the safety policy blocks this command"),
        "{}",
        bench.err()
    );
}

#[tokio::test]
async fn a_rerun_that_was_asked_for_and_is_skipped_says_why() {
    // `--rerun` with nobody to ask, then with `--yes`: the command needs a
    // confirmation neither gives. It is not run again, and not silently.
    for (yes, said) in [
        (
            false,
            "! not run again: it needs confirmation and nobody can be asked",
        ),
        (
            true,
            "! not run again: it needs confirmation, and `--yes` answers only for the repair",
        ),
    ] {
        let bench = Bench::unattended();
        let victim = bench.scratch("victim");
        std::fs::write(&victim, "kept").unwrap();
        bench.replies(proposing("true"));
        let last = failed(&format!("rm -rf {}", victim.display()), Some(1));
        repair(&bench, last, yes, true).await;
        assert!(victim.exists());
        let err = bench.err();
        assert!(err.contains("risk  needs confirmation"), "{err}");
        assert!(err.contains(said), "{err}");
        let asked = bench.last_question();
        assert!(!asked.contains("What it printed"), "{asked}");
    }

    // Without `--rerun` nothing was asked for, and nothing is said.
    let unasked = Bench::unattended();
    unasked.replies(proposing("true"));
    repair(&unasked, failed("rm -rf ./build", Some(1)), true, false).await;
    assert!(
        !unasked.err().contains("not run again"),
        "{}",
        unasked.err()
    );
}

#[tokio::test]
async fn a_command_that_succeeds_when_run_again_needs_no_repair() {
    let bench = Bench::unattended();
    assert_eq!(
        repair(&bench, failed("true", Some(1)), false, true).await,
        exit(0)
    );
    assert!(bench.fake.requests().is_empty(), "the model was not asked");
    assert!(bench.err().contains("it succeeded this time"));
}

#[tokio::test]
async fn a_line_typed_in_another_shell_is_not_run_under_this_one() {
    let bench = Bench::unattended();
    let again = bench.scratch("ran-again");
    bench.replies(proposing("true"));
    let last = failed(&format!("touch {}", again.display()), Some(1));
    assert_eq!(
        repair_typed_in(&bench, "fish", last, true, true).await,
        exit(0)
    );
    assert!(!again.exists());
    let err = bench.err();
    assert!(
        err.contains("! not run again: it was typed in fish, and commands are run here with sh"),
        "{err}"
    );

    // Nothing says which shell it was: it may not have been this one.
    let bench = Bench::unattended();
    bench.replies(proposing("true"));
    let last = failed(&format!("touch {}", again.display()), Some(1));
    repair_typed_in(&bench, UNKNOWN_SHELL, last, true, true).await;
    assert!(!again.exists());
    let err = bench.err();
    assert!(
        err.contains(
            "! not run again: the shell it was typed in is not known, and commands are run here \
             with sh"
        ),
        "{err}"
    );
}

#[tokio::test]
async fn a_repair_that_only_changes_the_shell_is_shown_and_not_run() {
    let bench = Bench::on(Capture::with_keys(
        terminal(),
        terminal(),
        [KeyCode::Char('n')],
    ));
    bench.replies(proposing("cd /usr/local"));
    assert_eq!(
        repair(&bench, failed("cd /usr/lcoal", Some(1)), false, false).await,
        exit(0)
    );
    let err = bench.err();
    assert!(err.contains("$ cd /usr/local"), "{err}");
    assert!(
        err.contains(
            "not run: `cd` changes the shell itself, so it has to be typed at your prompt"
        ),
        "{err}"
    );
    assert_eq!(err.matches("Run it?").count(), 0, "{err}");

    assert_eq!(shell_state_command("export PATH=$PATH:/x"), Some("export"));
    assert_eq!(shell_state_command("cd build && make"), None);
    assert_eq!(shell_state_command("cdk deploy"), None);
}

#[tokio::test]
async fn a_blocked_repair_is_not_run_and_no_repair_is_a_failure() {
    let bench = Bench::unattended();
    let marker = bench.scratch("ran");
    bench.replies(proposing(&denied_line(&marker)));
    assert_eq!(
        repair(&bench, failed("mkfs /tmp/x", Some(1)), true, false).await,
        exit(1)
    );
    assert!(!marker.exists(), "`--yes` does not answer for a denial");
    assert!(bench.err().contains("risk  blocked"));

    let bench = Bench::unattended();
    bench.replies(r#"{"command": "", "explanation": "nothing would make that work"}"#);
    assert_eq!(
        repair(&bench, failed("frobnicate", Some(127)), true, false).await,
        exit(1)
    );
    assert!(
        bench
            .err()
            .contains("! no repair found: nothing would make that work")
    );
}
