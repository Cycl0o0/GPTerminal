use gpterminal_ai::assist::AssistError;
use gpterminal_ui::Capture;

use super::*;
use crate::commands::run::testing::{Bench, pipe};

#[tokio::test]
async fn the_line_is_finished_for_the_shell_it_goes_back_to() {
    let bench = Bench::unattended();
    bench.replies(r#"{"command": "tar -xzf archive.tgz"}"#);
    let line = finished_line(
        &bench.ctx,
        &bench.client(),
        "fish",
        "tar extract archive.tgz",
    )
    .await
    .expect("a line");
    assert_eq!(line, "tar -xzf archive.tgz");
    let instructions = bench.fake.requests()[0]
        .system_text()
        .expect("instructions");
    assert!(
        instructions.contains("`fish` will run the line"),
        "the user's shell reads it, not the one commands are run with"
    );
    assert_eq!(bench.out(), "", "printing is the command's part");

    // A shell that could not be told: the one a command would be run with.
    bench.replies(r#"{"command": "ls"}"#);
    finished_line(&bench.ctx, &bench.client(), UNKNOWN_SHELL, "sl")
        .await
        .expect("a line");
    let instructions = bench.fake.requests()[1]
        .system_text()
        .expect("instructions");
    assert!(
        instructions.contains("`sh` will run the line"),
        "{instructions}"
    );
}

#[tokio::test]
async fn a_line_that_would_hold_a_mask_for_a_typed_secret_is_no_answer() {
    let bench = Bench::with(Capture::new(pipe(), pipe()), |env| {
        env.with("OPENAI_API_KEY", "sk-test-0123456789abcdefghij")
    });
    // The model was sent the mask and can only give it back.
    let masked = r#"{"command": "curl -H 'Authorization: Bearer «REDACTED»' example.com"}"#;
    bench.replies(masked);
    let refused = finished_line(
        &bench.ctx,
        &bench.client(),
        "sh",
        "crul -H 'Authorization: Bearer sk-test-0123456789abcdefghij' example.com",
    )
    .await
    .expect_err("the secret cannot be put back");
    let refused = refused
        .downcast_ref::<AssistError>()
        .expect("an assist error");
    assert_eq!(*refused, AssistError::MaskedSecret);
    assert!(refused.hint().is_some());
    let sent = bench.fake.requests()[0]
        .messages
        .last()
        .unwrap()
        .text()
        .into_owned();
    assert!(!sent.contains("sk-test-0123456789abcdefghij"), "{sent}");
}

#[tokio::test]
async fn a_line_the_policy_blocks_is_not_handed_back() {
    let bench = Bench::unattended();
    bench.replies(r#"{"command": "rm -rf ~"}"#);
    let refused = finished_line(&bench.ctx, &bench.client(), "bash", "rm -rf /tmp/x")
        .await
        .expect_err("a denied line is no answer");
    let failure = crate::report::failure_of(refused);
    assert_eq!(
        failure.message(),
        "the suggested line is blocked by the policy: rm targeting critical path: ~; \
         recursive force delete: rm -rf ~"
    );
    assert_eq!(failure.hint(), Some("the line as typed is left as it was"));
    assert_eq!(bench.out(), "");

    // A line that only needs confirmation is the user's to run.
    bench.replies(r#"{"command": "rm -rf /tmp/x"}"#);
    let line = finished_line(&bench.ctx, &bench.client(), "zsh", "rm -rf /tmp/x")
        .await
        .expect("a line");
    assert_eq!(line, "rm -rf /tmp/x");
}
