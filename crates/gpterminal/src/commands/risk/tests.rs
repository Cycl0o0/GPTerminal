use gpterminal_ui::{Caps, Capture, ColorLevel};
use serde_json::{Value, json};

use super::*;
use crate::commands::run::testing::{Bench, exit, pipe, status, terminal};

const OPINION: &str = r#"{"score": 8, "level": "safe", "summary": "deletes the build directory",
    "risks": ["the files cannot be brought back", "a wrong path deletes something else"]}"#;

/// Assesses `command` with the scripted model and returns the exit status.
async fn risk(bench: &Bench, command: &str, as_json: bool) -> String {
    let code = assess(
        &bench.ctx,
        &bench.executor(),
        Ok(bench.client()),
        command,
        as_json,
    )
    .await
    .expect("an assessment");
    status(code)
}

#[tokio::test]
async fn into_a_pipe_the_lines_of_3x_are_kept_and_the_policy_line_is_added() {
    let bench = Bench::unattended();
    bench.replies(OPINION);
    assert_eq!(
        risk(&bench, "rm -rf ./build", false).await,
        exit(0),
        "whatever the score"
    );
    let out = bench.out();
    let mut lines = out.lines();
    assert_eq!(lines.next(), Some("Evaluating risk of: rm -rf ./build"));
    let policy = lines.next().unwrap();
    assert!(policy.starts_with("Policy: needs_confirm ("), "{policy}");
    assert_eq!(
        lines.collect::<Vec<_>>(),
        [
            "",
            // The level follows the score, whatever label the model chose.
            "Risk Score: 8/10 [DANGER]",
            "deletes the build directory",
            "",
            "Risks:",
            "  - the files cannot be brought back",
            "  - a wrong path deletes something else",
            "",
        ]
    );
}

#[tokio::test]
async fn on_a_terminal_the_same_lines_are_printed_with_the_bullet_of_the_terminal() {
    // 3.x printed the preamble and the score line on a terminal too; a card
    // in their place would have dropped both.
    let bench = Bench::on(Capture::new(terminal(), terminal()));
    bench.replies(OPINION);
    assert_eq!(risk(&bench, "rm -rf /", false).await, exit(0));
    let out = bench.out();
    let mut lines = out.lines();
    assert_eq!(lines.next(), Some("Evaluating risk of: rm -rf /"));
    let policy = lines.next().unwrap();
    assert!(policy.starts_with("Policy: denied ("), "{policy}");
    assert_eq!(
        lines.collect::<Vec<_>>(),
        [
            "",
            "Risk Score: 8/10 [DANGER]",
            "deletes the build directory",
            "",
            "Risks:",
            "  * the files cannot be brought back",
            "  * a wrong path deletes something else",
            "",
        ]
    );
}

#[tokio::test]
async fn in_colour_the_policy_line_and_the_score_carry_the_colour_of_what_they_say() {
    let colour = Caps::new(ColorLevel::Ansi16, true, Some(100), true);
    let bench = Bench::on(Capture::new(colour, colour));
    bench.replies(OPINION);
    assert_eq!(risk(&bench, "ls -la", false).await, exit(0));
    let printed = bench.styled_out();

    // The two lines once more, in the roles they must have: what the
    // command printed holds them byte for byte.
    let reference = Capture::new(colour, colour);
    let out = reference.term().out();
    out.styled(Role::Success, "Policy: allowed").unwrap();
    out.styled(Role::Danger, "Risk Score: 8/10 [DANGER]")
        .unwrap();
    for line in reference.out().lines() {
        assert!(line.contains('\u{1b}'), "{line:?} is styled");
        assert!(printed.contains(line), "{printed:?} lacks {line:?}");
    }
    let bullet = colour.glyphs().bullet;
    assert!(
        printed.contains(&format!("  {bullet} the files cannot be brought back")),
        "{printed:?}"
    );
}

#[tokio::test]
async fn the_json_document_stays_json_whatever_the_command_and_the_model_say() {
    let command = "echo 'line \u{2028} override \u{202e} del \u{7f}\nbreak'";
    // The assessment folds white space and drops controls; an override stays.
    let summary = "prints \u{202e}txt.exe";
    let bench = Bench::unattended();
    bench.replies(
        json!({ "score": 1, "level": "safe", "summary": summary, "risks": [] }).to_string(),
    );
    assert_eq!(risk(&bench, command, true).await, exit(0));
    let printed = bench.out();
    assert!(printed.contains("\\u202e"), "{printed:?}");
    let document: Value = serde_json::from_str(&printed).expect("one JSON document");
    assert_eq!(document["command"], command);
    assert_eq!(document["risk"]["summary"], summary);
}

#[tokio::test]
async fn the_json_document_holds_the_verdict_and_the_assessment() {
    let bench = Bench::unattended();
    bench.replies(OPINION);
    assert_eq!(risk(&bench, "ls -la", true).await, exit(0));
    let document: Value = serde_json::from_str(&bench.out()).expect("one JSON document");
    assert_eq!(
        document,
        json!({
            "command": "ls -la",
            "policy": { "decision": "allowed", "reasons": [] },
            "risk": {
                "score": 8,
                "level": "danger",
                "summary": "deletes the build directory",
                "risks": [
                    "the files cannot be brought back",
                    "a wrong path deletes something else",
                ],
            },
        })
    );
}

#[tokio::test]
async fn without_a_provider_the_verdict_is_still_given_and_the_command_fails() {
    for as_json in [false, true] {
        let bench = Bench::with(Capture::new(pipe(), pipe()), |env| {
            env.with("OPENAI_API_KEY", "sk-test-0123456789abcdefghij")
        });
        let no_client = Err(anyhow::anyhow!(
            "the key sk-test-0123456789abcdefghij was refused"
        ));
        let failed = assess(
            &bench.ctx,
            &bench.executor(),
            no_client,
            "rm -rf /",
            as_json,
        )
        .await;
        assert!(failed.is_err(), "the reason goes to standard error");
        let out = bench.out();
        if as_json {
            let document: Value = serde_json::from_str(&out).expect("one JSON document");
            assert_eq!(document["policy"]["decision"], "denied");
            assert!(document.get("risk").is_none());
            assert_eq!(document["error"], "the key «REDACTED» was refused");
        } else {
            assert!(out.contains("Policy: denied ("), "{out}");
            assert!(!out.contains("Risk Score"), "{out}");
        }
    }
}
