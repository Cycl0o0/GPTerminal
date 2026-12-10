use crossterm::event::KeyCode;
use gpterminal_exec::{Consent, Decision, Termination};

use super::super::testing::{Bench, denied_line, exit, proposing, status};
use super::super::*;

async fn run_request(bench: &Bench, yes: bool) -> String {
    let code = plan_and_run(
        &bench.ctx,
        &bench.client(),
        &bench.executor(),
        "do the thing",
        yes,
    )
    .await
    .expect("the workflow ends without an error");
    status(code)
}

fn keys(text: &str) -> Vec<KeyCode> {
    text.chars().map(KeyCode::Char).collect()
}

#[tokio::test]
async fn enter_runs_an_allowed_command_and_its_output_and_status_come_back() {
    // Enter at the review, `n` at the offer of a correction.
    let bench = Bench::at_terminal(&[KeyCode::Enter, KeyCode::Char('n')]);
    bench.replies(proposing("printf 'made it'; exit 3"));

    assert_eq!(run_request(&bench, false).await, exit(3));
    assert_eq!(bench.out(), "made it\n", "an open last line is ended");
    let err = bench.err();
    assert!(err.contains("does what was asked"), "{err}");
    assert!(err.contains("$ printf 'made it'; exit 3"), "{err}");
    assert!(err.contains("risk  allowed"), "{err}");
    assert!(err.contains("x exit status 3"), "{err}");
    assert_eq!(
        bench.fake.requests().len(),
        1,
        "no correction was asked for"
    );
}

#[tokio::test]
async fn a_command_that_needs_confirmation_runs_on_y_and_never_on_enter() {
    for (pressed, survives, ends) in [
        (KeyCode::Enter, true, exit(1)),
        (KeyCode::Char('y'), false, exit(0)),
    ] {
        let bench = Bench::at_terminal(&[pressed]);
        let victim = bench.scratch("victim");
        std::fs::write(&victim, "kept").unwrap();
        let command = format!("rm -rf {}", victim.display());
        assert_eq!(
            bench.executor().classify(&command).decision(),
            Decision::NeedsConfirm
        );
        bench.replies(proposing(&command));

        assert_eq!(run_request(&bench, false).await, ends);
        assert_eq!(victim.exists(), survives, "{pressed:?}");
        assert!(bench.err().contains("risk  needs confirmation"));
    }
}

#[tokio::test]
async fn anything_but_a_clear_yes_runs_nothing() {
    // 3.x ran the command on every answer except `e` and `n`, end of input
    // included.
    let benches = [
        Bench::at_terminal(&keys("q")),
        Bench::at_terminal(&keys("x")),
        Bench::at_terminal(&[KeyCode::Esc]),
        Bench::at_terminal(&[]),
        Bench::unattended(),
    ];
    for bench in benches {
        let marker = bench.scratch("ran");
        bench.replies(proposing(&format!("touch {}", marker.display())));
        assert_eq!(run_request(&bench, false).await, exit(1));
        assert!(!marker.exists());
    }

    let interrupted = Bench::at_terminal(&[KeyCode::Char('c')]);
    interrupted.replies(proposing("true"));
    // A plain `c` is an unknown key; Ctrl-C is the interruption.
    assert_eq!(run_request(&interrupted, false).await, exit(1));
}

#[tokio::test]
async fn yes_runs_what_needs_confirmation_and_never_what_is_denied() {
    let bench = Bench::unattended();
    let victim = bench.scratch("victim");
    std::fs::write(&victim, "gone soon").unwrap();
    bench.replies(proposing(&format!("rm -rf {}", victim.display())));
    assert_eq!(run_request(&bench, true).await, exit(0));
    assert!(!victim.exists());

    let bench = Bench::unattended();
    let marker = bench.scratch("ran");
    let denied = denied_line(&marker);
    bench.replies(proposing(&denied));
    assert_eq!(
        bench.executor().classify(&denied).decision(),
        Decision::Denied
    );
    assert_eq!(run_request(&bench, true).await, exit(1));
    assert!(!marker.exists(), "`--yes` does not answer for a denial");
    let err = bench.err();
    assert!(err.contains("risk  blocked"), "{err}");
    assert!(
        err.contains("not run: the safety policy blocks this command"),
        "{err}"
    );
    assert_eq!(
        bench.fake.requests().len(),
        1,
        "a blocked command is not a failure to correct"
    );
}

#[tokio::test]
async fn an_edited_command_is_classified_again_and_an_empty_edit_is_refused() {
    // `e`, clear the line, Enter (empty: refused); `e`, clear, type a
    // denied command, Enter.
    let bench = Bench::on(gpterminal_ui::Capture::with_keys(
        super::super::testing::terminal(),
        super::super::testing::terminal(),
        edit_keys(),
    ));
    let marker = bench.scratch("original-ran");
    bench.replies(proposing(&format!("touch {}", marker.display())));

    assert_eq!(run_request(&bench, false).await, exit(1));
    let err = bench.err();
    assert!(err.contains("an empty command cannot be run"), "{err}");
    assert!(err.contains(&format!("$ {TYPED_IN}")), "{err}");
    assert!(err.contains("risk  blocked"), "{err}");
    assert!(!marker.exists());
}

/// What the edit leaves on the line: denied by the policy, and without
/// effect if it ran all the same.
const TYPED_IN: &str = "mkfs.ext4 /nonexistent-device";

/// Clears the proposed line twice: once to leave it empty, once to type a
/// command the policy denies.
fn edit_keys() -> Vec<crossterm::event::KeyEvent> {
    use crossterm::event::{KeyEvent, KeyModifiers};
    let clear = KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL);
    let mut pressed = vec![KeyCode::Char('e').into(), clear, KeyCode::Enter.into()];
    pressed.push(KeyCode::Char('e').into());
    pressed.push(clear);
    pressed.extend(TYPED_IN.chars().map(|c| KeyEvent::from(KeyCode::Char(c))));
    pressed.push(KeyCode::Enter.into());
    pressed
}

#[tokio::test]
async fn a_failed_command_is_corrected_once_with_what_it_printed() {
    // Enter runs the plan, Enter takes the offer, `y` runs the correction.
    let bench = Bench::at_terminal(&[KeyCode::Enter, KeyCode::Enter, KeyCode::Char('y')]);
    bench.replies(proposing("echo no such option >&2; exit 2"));
    bench.replies(proposing("printf corrected; exit 5"));

    assert_eq!(
        run_request(&bench, false).await,
        exit(5),
        "the status of the last command that ran"
    );
    assert_eq!(bench.out(), "no such option\ncorrected\n");
    let asked = bench.last_question();
    assert!(asked.contains("Failed command (exit status 2)"), "{asked}");
    assert!(asked.contains("no such option"), "{asked}");
    assert!(asked.contains("do the thing"), "{asked}");
    assert_eq!(bench.fake.requests().len(), 2, "one correction, not a loop");
}

#[tokio::test]
async fn declining_the_correction_leaves_the_first_failure_as_the_status() {
    let bench = Bench::at_terminal(&[KeyCode::Enter, KeyCode::Enter, KeyCode::Char('n')]);
    let marker = bench.scratch("second-ran");
    bench.replies(proposing("exit 4"));
    bench.replies(proposing(&format!("touch {}", marker.display())));
    assert_eq!(run_request(&bench, false).await, exit(4));
    assert!(!marker.exists());
}

#[tokio::test]
async fn the_model_explains_a_command_on_demand_and_only_then() {
    let bench = Bench::at_terminal(&keys("?n"));
    bench.replies(proposing("true"));
    bench.replies(r#"{"score": 2, "level": "danger", "summary": "does nothing", "risks": []}"#);

    assert_eq!(run_request(&bench, false).await, exit(1));
    let err = bench.err();
    assert!(err.contains("advisory  2/10 safe - does nothing"), "{err}");
    assert_eq!(bench.fake.requests().len(), 2);

    let unasked = Bench::at_terminal(&keys("n"));
    unasked.replies(proposing("true"));
    run_request(&unasked, false).await;
    assert_eq!(
        unasked.fake.requests().len(),
        1,
        "no model call before the prompt"
    );
}

#[tokio::test]
async fn a_model_that_knows_no_command_ends_the_run_with_its_reason() {
    let bench = Bench::unattended();
    bench.replies(r#"{"command": "", "explanation": "that cannot be done from a shell"}"#);
    assert_eq!(run_request(&bench, true).await, exit(1));
    assert!(
        bench
            .err()
            .contains("! no command for that: that cannot be done from a shell"),
        "{}",
        bench.err()
    );
}

#[tokio::test]
async fn a_hook_that_fails_is_reported_and_stops_nothing() {
    let bench = Bench::configured("hooks:\n  pre_command:\n    - command: exit 9\n");
    bench.replies(proposing("printf ran"));
    assert_eq!(run_request(&bench, true).await, exit(0));
    assert_eq!(bench.out(), "ran\n");
    let err = bench.err();
    assert!(
        err.contains("! hook pre_command #1 exited with status 9"),
        "{err}"
    );
}

#[tokio::test]
async fn a_command_that_outlives_the_time_limit_is_stopped_and_said_to_be() {
    let bench = Bench::configured("command_timeout: 1\n");
    bench.replies(proposing("echo started; sleep 30; echo never"));
    bench.replies(r#"{"command": "", "explanation": "it only waits"}"#);
    // 124 is what `timeout` reports, and what a shell would show for it.
    assert_eq!(run_request(&bench, true).await, exit(124));
    assert_eq!(bench.out(), "started\n");
    let err = bench.err();
    assert!(
        err.contains(
            "x stopped at the time limit of 1s; `gpterminal config set command_timeout <seconds>` changes it"
        ),
        "{err}"
    );
    assert!(
        err.contains("! no correction found: it only waits"),
        "{err}"
    );
}

#[tokio::test]
async fn ctrl_c_at_a_terminal_ends_the_line_the_terminal_wrote_on() {
    // The terminal echoes `^C` on the line the output stopped at. A run
    // that was told to stop never starts, which is all this needs: the
    // line is ended for a Ctrl-C, on a terminal, where the output shows.
    for (at_terminal, signal, live, expected) in [
        (true, Termination::Interrupt, Live::Out, "\n"),
        (true, Termination::Interrupt, Live::Err, "\n"),
        // The caller's spinner is on that line and clears it.
        (true, Termination::Interrupt, Live::Hidden, ""),
        // The terminal writes nothing for a SIGTERM.
        (true, Termination::Terminate, Live::Out, ""),
        (false, Termination::Interrupt, Live::Out, ""),
    ] {
        let bench = if at_terminal {
            Bench::at_terminal(&[])
        } else {
            Bench::unattended()
        };
        let executor = bench.executor();
        let command = executor
            .classify("echo never")
            .authorize(Consent::None)
            .expect("allowed");
        bench.ctx.interrupts.deliver(signal);
        let stopped = executor
            .captured(&bench.ctx, &command, None, live)
            .await
            .expect_err("the run was told to stop");
        assert!(stopped.is_cancelled());
        assert_eq!(
            bench.err(),
            expected,
            "{signal:?} {live:?}, terminal: {at_terminal}"
        );
        assert_eq!(bench.out(), "");
    }
}
