use crossterm::event::KeyCode;
use gpterminal_exec::Decision;
use gpterminal_ui::Capture;

use super::super::*;
use crate::commands::run::testing::{Bench, denied_line, exit, pipe, proposing, status, terminal};

async fn vibe(bench: &Bench, piped: Option<&[u8]>, yes: bool) -> String {
    let described = Described::from("do the thing", piped.map(<[u8]>::to_vec)).unwrap();
    let code = describe_and_run(
        &bench.ctx,
        &bench.client(),
        &bench.executor(),
        described,
        yes,
    )
    .await
    .expect("the workflow ends without an error");
    status(code)
}

#[tokio::test]
async fn into_a_pipe_only_the_command_is_printed_and_nothing_runs() {
    let bench = Bench::on(Capture::with_keys(pipe(), terminal(), [KeyCode::Char('y')]));
    let marker = bench.scratch("ran");
    let command = format!("touch {}", marker.display());
    bench.replies(proposing(&command));
    assert_eq!(vibe(&bench, None, false).await, exit(0));
    assert_eq!(bench.out(), format!("{command}\n"));
    assert_eq!(bench.err(), "", "nothing is asked and nothing is said");
    assert!(!marker.exists());
}

#[tokio::test]
async fn the_end_of_a_pipe_is_not_consent() {
    // 3.x read the description from the pipe and then took the pipe's end
    // for a yes. Here nobody can be asked at all.
    let bench = Bench::on(Capture::new(terminal(), terminal()));
    let marker = bench.scratch("ran");
    bench.replies(proposing(&format!("touch {}", marker.display())));
    assert_eq!(vibe(&bench, Some(b"some input\n"), false).await, exit(0));
    assert!(!marker.exists());
    assert!(bench.out().starts_with("touch "));
    assert!(
        bench
            .err()
            .contains("- not run: there is no terminal to confirm on; pass `--yes` to run it"),
        "{}",
        bench.err()
    );
}

#[tokio::test]
async fn with_input_piped_in_the_terminal_is_asked_and_the_command_reads_the_input() {
    let bench = Bench::on(Capture::with_terminal_keys(
        terminal(),
        terminal(),
        [KeyCode::Char('y')],
    ));
    let copy = bench.scratch("copy");
    bench.replies(proposing(&format!("cat > {}", copy.display())));
    assert_eq!(vibe(&bench, Some(b"one\ntwo\n"), false).await, exit(0));
    assert_eq!(std::fs::read(&copy).unwrap(), b"one\ntwo\n");
    let asked = bench.last_question();
    assert!(asked.contains("Attached input"), "{asked}");
    assert!(asked.contains("one\ntwo"), "{asked}");
    assert!(bench.err().contains("Run it?"));
}

#[tokio::test]
async fn yes_prints_the_command_then_runs_it_and_returns_its_status() {
    let bench = Bench::unattended();
    bench.replies(proposing("exit 7"));
    assert_eq!(vibe(&bench, None, true).await, exit(7));
    assert_eq!(bench.out(), "exit 7\n");
    assert!(bench.err().contains("x exit status 7"), "{}", bench.err());

    let by_flag = Bench::unattended();
    let victim = by_flag.scratch("victim");
    std::fs::write(&victim, "gone soon").unwrap();
    by_flag.replies(proposing(&format!("rm -rf {}", victim.display())));
    assert_eq!(vibe(&by_flag, None, true).await, exit(0));
    assert!(!victim.exists());
    assert!(
        by_flag.err().contains("running it because of `--yes`"),
        "{}",
        by_flag.err()
    );

    let denied = Bench::unattended();
    let marker = denied.scratch("ran");
    let line = denied_line(&marker);
    assert_eq!(
        denied.executor().classify(&line).decision(),
        Decision::Denied
    );
    denied.replies(proposing(&line));
    assert_eq!(vibe(&denied, None, true).await, exit(1));
    assert!(!marker.exists(), "`--yes` does not answer for a denial");
    assert_eq!(
        denied.out(),
        "",
        "a blocked command is not handed on either"
    );
    assert!(denied.err().contains("risk  blocked"));
}
