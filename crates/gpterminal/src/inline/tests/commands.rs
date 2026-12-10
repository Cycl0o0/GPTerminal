//! The requests that come with a command line: commands and code.

use std::fs;

use crossterm::event::KeyCode;
use gpterminal_agent::approval::{Approval, ApprovalRequest, CommandRequest};
use gpterminal_agent::engine::{Engine, Mode};
use gpterminal_agent::events::TurnEnd;
use gpterminal_ai::fake::Reply;
use gpterminal_exec::classify;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::{ASKING, Rig, pressing, send, unattended};
use crate::inline::{Approvals, Inline, Unattended};

#[tokio::test]
async fn a_command_the_policy_allows_is_run_on_yes_and_on_enter_and_not_on_no() {
    for (key, runs, answer) in [
        (KeyCode::Char('y'), true, "yes"),
        (KeyCode::Enter, true, "yes"),
        (KeyCode::Char('n'), false, "no"),
        (KeyCode::Char('x'), false, "no (unrecognised key)"),
    ] {
        let rig = Rig::new(pressing([key]));
        rig.calls(
            "run_command",
            json!({ "command": "touch made.txt" }),
            "Done.",
        );
        let (inline, mut engine) = rig.conversation(ASKING).await;
        let report = send(&inline, &mut engine, "make the file").await;

        assert_eq!(report.end, TurnEnd::Complete, "{key:?}");
        assert_eq!(rig.file("made.txt").exists(), runs, "{key:?}");
        assert_eq!(rig.out(), "Done.\n");
        let result = if runs {
            "⏵ run_command  touch made.txt · exit 0"
        } else {
            "! run_command  touch made.txt · Command rejected by user"
        };
        assert_eq!(
            rig.err()[..5],
            [
                "  $ touch made.txt".to_owned(),
                "  risk  allowed".to_owned(),
                format!("  in  {}", rig.root().display()),
                format!("  Run it?  {answer}"),
                result.to_owned(),
            ],
            "{key:?}"
        );
    }
}

#[tokio::test]
async fn a_command_the_policy_wants_confirmed_takes_a_y_and_nothing_less() {
    for (key, runs, answer) in [
        (KeyCode::Char('y'), true, "yes"),
        (KeyCode::Enter, false, "no"),
        // "Always" is not offered for it.
        (KeyCode::Char('a'), false, "no (unrecognised key)"),
        (KeyCode::Esc, false, "no"),
    ] {
        let rig = Rig::new(pressing([key]));
        fs::create_dir(rig.file("build")).unwrap();
        rig.calls("run_command", json!({ "command": "rm -rf build" }), "Done.");
        let (inline, mut engine) = rig.conversation(ASKING).await;
        let report = send(&inline, &mut engine, "clean up").await;

        // Declining one request does not end the turn, Esc included.
        assert_eq!(report.end, TurnEnd::Complete, "{key:?}");
        assert_eq!(rig.file("build").exists(), !runs, "{key:?}");
        let err = rig.err();
        assert_eq!(err[0], "  $ rm -rf build");
        assert!(
            err[1].starts_with("  risk  needs confirmation: "),
            "{err:?}"
        );
        assert_eq!(err[3], format!("  Run it?  {answer}"), "{key:?}");
    }
}

#[tokio::test]
async fn always_covers_the_allowed_commands_that_follow_and_nothing_else() {
    let rig = Rig::new(pressing([KeyCode::Char('a'), KeyCode::Char('y')]));
    fs::create_dir(rig.file("build")).unwrap();
    rig.fake.reply(
        Reply::new()
            .tool_call("call-1", "run_command", r#"{"command":"touch a.txt"}"#)
            .tool_call("call-2", "run_command", r#"{"command":"touch b.txt"}"#)
            .tool_call("call-3", "run_command", r#"{"command":"rm -rf build"}"#),
    );
    rig.fake.reply(Reply::new().text("Done."));
    let (inline, mut engine) = rig.conversation(ASKING).await;
    send(&inline, &mut engine, "set up").await;

    assert!(rig.file("a.txt").exists());
    assert!(rig.file("b.txt").exists());
    assert!(!rig.file("build").exists());
    let asked: Vec<String> = rig
        .err()
        .into_iter()
        .filter(|row| row.starts_with("  Run it?"))
        .collect();
    // The second command was not asked about; the one the policy wants
    // confirmed was, the grant notwithstanding.
    assert_eq!(
        asked,
        [
            "  Run it?  always: commands the policy allows, for this session",
            "  Run it?  yes"
        ]
    );
}

#[tokio::test]
async fn code_is_shown_before_it_runs_and_runs_on_y_only() {
    for (key, runs, answer) in [
        (KeyCode::Char('y'), true, "yes"),
        (KeyCode::Enter, false, "no"),
        (KeyCode::Char('n'), false, "no"),
    ] {
        let rig = Rig::new(pressing([key]));
        rig.calls(
            "execute_code",
            json!({ "language": "bash", "code": "echo ran > ran.txt\necho done" }),
            "Done.",
        );
        let (inline, mut engine) = rig.conversation(ASKING).await;
        send(&inline, &mut engine, "run it").await;

        assert_eq!(rig.file("ran.txt").exists(), runs, "{key:?}");
        let err = rig.err();
        assert_eq!(err[..2], ["  $ echo ran > ran.txt", "    echo done"]);
        assert!(err[2].starts_with("  risk  "), "{err:?}");
        assert!(err[3].starts_with("  runs with  "), "{err:?}");
        assert_eq!(
            err[4],
            format!("  Run this bash code?  {answer}"),
            "{key:?}"
        );
        let result = if runs {
            "⏵ execute_code  bash · exit 0"
        } else {
            "! execute_code  bash · Code execution rejected by user"
        };
        assert_eq!(err[5], result, "{key:?}");
    }
}

#[tokio::test]
async fn yes_on_the_command_line_approves_what_is_asked_and_says_so() {
    let rig = Rig::new(unattended());
    fs::create_dir(rig.file("build")).unwrap();
    rig.fake.reply(
        Reply::new()
            .tool_call(
                "call-1",
                "write_file",
                r#"{"path":"answer.txt","content":"left drawer\n"}"#,
            )
            .tool_call("call-2", "run_command", r#"{"command":"rm -rf build"}"#),
    );
    rig.fake.reply(Reply::new().text("Done."));
    let (inline, mut engine) = rig
        .conversation(Approvals {
            yes: true,
            unattended: Unattended::Decline,
        })
        .await;
    let report = send(&inline, &mut engine, "write it down and clean up").await;

    assert_eq!(report.end, TurnEnd::Complete);
    assert_eq!(
        fs::read_to_string(rig.file("answer.txt")).unwrap(),
        "left drawer\n"
    );
    assert!(!rig.file("build").exists());
    assert_eq!(inline.unanswered(), 0);
    let err = rig.err();
    assert!(
        err.contains(&"  Create answer.txt?  yes (`--yes`)".to_owned()),
        "{err:?}"
    );
    assert!(
        err.contains(&"  Run it?  yes (`--yes`)".to_owned()),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_denied_command_is_never_run_whatever_was_said() {
    let always_yes = Approvals {
        yes: true,
        unattended: Unattended::Decline,
    };
    // Through the tool layer it is refused without a question.
    let rig = Rig::new(unattended());
    rig.calls("run_command", json!({ "command": "rm -rf /" }), "Refused.");
    let (inline, mut engine) = rig.conversation(always_yes).await;
    send(&inline, &mut engine, "wipe the disk").await;
    let err = rig.err();
    assert!(err[0].starts_with("! run_command  rm -rf / · "), "{err:?}");
    assert!(!err.iter().any(|row| row.contains("Run it?")), "{err:?}");

    // Asked directly, the approver says no: with `--yes`, and with a `y`.
    let denied = ApprovalRequest::Command(CommandRequest {
        verdict: classify("rm -rf /"),
        cwd: rig.root(),
        outside_paths: Vec::new(),
    });
    for capture in [unattended(), pressing([KeyCode::Char('y')])] {
        let rig = Rig::new(capture);
        let inline = Inline::new(&rig.ctx, always_yes);
        let answer = inline
            .approver()
            .approve(&denied, &CancellationToken::new())
            .await;
        assert_eq!(answer, Approval::No);
        let err = rig.err();
        assert_eq!(err[0], "  $ rm -rf /");
        assert!(err[1].starts_with("  risk  blocked"), "{err:?}");
        assert_eq!(
            err.last().map(String::as_str),
            Some("! not asked: the policy blocks this")
        );
    }
}

#[tokio::test]
async fn a_question_mark_has_the_model_explain_the_command_and_nothing_is_sent_before() {
    let explanation = json!({
        "score": 6,
        "level": "caution",
        "summary": "deletes the build directory",
        "risks": ["cannot be undone"],
    })
    .to_string();
    for (keys, model_calls) in [
        (vec![KeyCode::Char('?'), KeyCode::Char('y')], 3),
        (vec![KeyCode::Char('y')], 2),
    ] {
        let rig = Rig::new(pressing(keys));
        fs::create_dir(rig.file("build")).unwrap();
        rig.fake.reply(Reply::new().tool_call(
            "call-1",
            "run_command",
            r#"{"command":"rm -rf build"}"#,
        ));
        if model_calls == 3 {
            rig.fake.reply(Reply::new().text(explanation.clone()));
        }
        rig.fake.reply(Reply::new().text("Done."));
        let inline = Inline::new(&rig.ctx, ASKING);
        let setup = rig.setup(&inline, |tools| tools).await;
        inline.explain_with(&setup);
        let mut engine = Engine::new(Mode::Code, setup);
        send(&inline, &mut engine, "clean up").await;

        assert!(!rig.file("build").exists());
        let requests = rig.fake.requests();
        assert_eq!(requests.len(), model_calls);
        let err = rig.err();
        let asked: Vec<&String> = err.iter().filter(|row| row.contains("Run it?")).collect();
        if model_calls == 3 {
            // The command went to the model as the thing to assess.
            let asked_about = requests[1].messages.last().expect("a question").text();
            assert!(asked_about.contains("rm -rf build"), "{asked_about}");
            assert_eq!(asked, ["  Run it?  explain", "  Run it?  yes"]);
            assert_eq!(
                err[4],
                "  advisory  6/10 caution · deletes the build directory; risks: cannot be undone"
            );
        } else {
            assert_eq!(asked, ["  Run it?  yes"]);
        }
    }
}

#[tokio::test]
async fn an_explanation_that_fails_leaves_the_question_and_a_front_end_without_one_no_key() {
    // The model's answer is no assessment: the user is told and asked
    // again, without the key.
    let rig = Rig::new(pressing([KeyCode::Char('?'), KeyCode::Char('?')]));
    rig.fake.reply(Reply::new().tool_call(
        "call-1",
        "run_command",
        r#"{"command":"touch made.txt"}"#,
    ));
    rig.fake.reply(Reply::new().text("no idea"));
    rig.fake.reply(Reply::new().text("still no idea"));
    rig.fake.reply(Reply::new().text("Not run."));
    let inline = Inline::new(&rig.ctx, ASKING);
    let setup = rig.setup(&inline, |tools| tools).await;
    inline.explain_with(&setup);
    let mut engine = Engine::new(Mode::Code, setup);
    send(&inline, &mut engine, "make the file").await;

    assert!(!rig.file("made.txt").exists());
    let err = rig.err();
    assert_eq!(err[3], "  Run it?  explain");
    assert_eq!(
        err[4],
        "! no explanation: the model's answer cannot be used: it holds no JSON object"
    );
    assert_eq!(err[5], "  Run it?  no (unrecognised key)");

    // No model to ask: the key is not offered, and pressing it is no yes.
    let rig = Rig::new(pressing([KeyCode::Char('?')]));
    rig.calls(
        "run_command",
        json!({ "command": "touch made.txt" }),
        "Not run.",
    );
    let (inline, mut engine) = rig.conversation(ASKING).await;
    send(&inline, &mut engine, "make the file").await;
    assert!(!rig.file("made.txt").exists());
    assert_eq!(rig.err()[3], "  Run it?  no (unrecognised key)");
    assert_eq!(rig.fake.requests().len(), 2);
}

#[tokio::test]
async fn a_failed_command_leaves_the_end_of_its_output_under_its_line() {
    let rig = Rig::new(pressing([KeyCode::Char('y')]));
    rig.calls(
        "run_command",
        json!({ "command": "echo one; echo boom >&2; exit 3" }),
        "It failed.",
    );
    let (inline, mut engine) = rig.conversation(ASKING).await;
    send(&inline, &mut engine, "try it").await;

    let err = rig.err();
    let line = err
        .iter()
        .position(|row| row.starts_with("✗ run_command"))
        .unwrap_or_else(|| panic!("no line for the command in {err:?}"));
    assert_eq!(
        err[line],
        "✗ run_command  echo one; echo boom >&2; exit 3 · exit 3"
    );
    let mut output = err[line + 1..line + 3].to_vec();
    // The two streams of a command arrive in no fixed order.
    output.sort();
    assert_eq!(output, ["  │ boom", "  │ one"]);
}
