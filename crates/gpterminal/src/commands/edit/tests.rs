use std::fs;

use crossterm::event::KeyCode;
use gpterminal_ai::fake::Reply;
use gpterminal_ui::Dismissed;
use gpterminal_ui::components::{Answer, Reason};

use super::*;
use crate::commands::read::testing::Rig;

const KEY: &str = "sk-proj-abcdefghijklmnopqrstuvwxyz0123456789ABCD";

fn plan(summary: &str, content: &str) -> String {
    serde_json::json!({"summary": summary, "content": content}).to_string()
}

async fn edit_in(rig: &Rig, client: &Client, file: &str, yes: bool) -> anyhow::Result<ExitCode> {
    edit(
        &rig.ctx,
        client,
        rig.dir.path(),
        Path::new(file),
        "say hello to the world",
        yes,
    )
    .await
}

fn failure(result: anyhow::Result<ExitCode>) -> Failure {
    crate::report::failure_of(result.expect_err("the edit is refused"))
}

#[tokio::test]
async fn an_approved_change_is_written_and_shown_as_a_diff() {
    let rig = Rig::piped();
    rig.write("greet.txt", "hello\nbye\n");
    rig.fake
        .reply(Reply::new().text(plan("Greet the world", "hello world\nbye\n")));

    let code = edit_in(&rig, &rig.client(), "greet.txt", true)
        .await
        .unwrap();

    assert_eq!(code, ExitCode::SUCCESS);
    assert_eq!(rig.read("greet.txt"), "hello world\nbye\n");
    assert_eq!(
        rig.out(),
        "diff --git a/greet.txt b/greet.txt\n--- a/greet.txt\n+++ b/greet.txt\n\
         @@ -1,2 +1,2 @@\n-hello\n+hello world\n bye\n"
    );
    assert_eq!(rig.err(), "Greet the world\n✓ wrote greet.txt\n");

    let (system, user, request) = rig.sent();
    assert!(system.starts_with("You are GPTerminal's file editor.\n"));
    assert!(system.contains("[System Context]"));
    assert_eq!(
        user,
        "Target file: greet.txt\n\nInstruction:\nsay hello to the world\n\n\
         Current content:\n```text\nhello\nbye\n```"
    );
    assert!(request.json);
}

#[tokio::test]
async fn the_answer_at_the_prompt_decides() {
    let written = Rig::at_terminal(&[KeyCode::Char('y')]);
    written.write("greet.txt", "hello\n");
    written.answers(&plan("", "hello world\n"));
    let code = edit_in(&written, &written.client(), "greet.txt", false)
        .await
        .unwrap();
    assert_eq!(code, ExitCode::SUCCESS);
    assert_eq!(written.read("greet.txt"), "hello world\n");
    let shown = written.out();
    assert!(shown.contains("greet.txt"), "{shown}");
    assert!(
        shown.contains("-hello") && shown.contains("+hello world"),
        "{shown}"
    );
    assert!(
        written
            .err()
            .contains("Write the change to greet.txt?  yes"),
        "{}",
        written.err()
    );

    // Enter never approves a write, and neither does any other key.
    for key in [KeyCode::Enter, KeyCode::Char('n'), KeyCode::Esc] {
        let declined = Rig::at_terminal(&[key]);
        declined.write("greet.txt", "hello\n");
        declined.answers(&plan("", "hello world\n"));
        let code = edit_in(&declined, &declined.client(), "greet.txt", false)
            .await
            .unwrap();
        assert_eq!(code, ExitCode::FAILURE, "{key:?}");
        assert_eq!(declined.read("greet.txt"), "hello\n", "{key:?}");
        assert!(
            declined.err().ends_with("- left greet.txt unchanged\n"),
            "{}",
            declined.err()
        );
    }
}

#[test]
fn ctrl_c_at_the_prompt_ends_the_command_as_an_interruption() {
    let rig = Rig::piped();
    let answer = Answer::no(Reason::Dismissed(Dismissed::Interrupted));
    let ended = write::declined(&rig.ctx, &answer, "left greet.txt unchanged", "write");
    assert_eq!(failure(ended).exit_code(), 130);
    assert_eq!(rig.err(), "");
}

#[tokio::test]
async fn without_a_terminal_nothing_is_written_unless_yes_was_passed() {
    // 3.x read the end of input as yes: `edit f "..." </dev/null` wrote.
    let rig = Rig::piped();
    rig.write("greet.txt", "hello\n");
    rig.answers(&plan("", "hello world\n"));

    let unasked = failure(edit_in(&rig, &rig.client(), "greet.txt", false).await);

    assert_eq!(unasked.message(), "left greet.txt unchanged");
    assert_eq!(
        unasked.hint(),
        Some("pass `--yes` to write without being asked")
    );
    assert_eq!(unasked.exit_code(), 1);
    assert_eq!(rig.read("greet.txt"), "hello\n");
}

#[tokio::test]
async fn a_reply_without_content_is_asked_for_again_and_never_empties_the_file() {
    let rig = Rig::piped();
    rig.write("greet.txt", "hello\n");
    // 3.x read this reply as an empty file and wrote it.
    rig.answers(r#"{"summary":"No changes needed"}"#);
    rig.answers("I cannot do that.");

    let unusable = failure(edit_in(&rig, &rig.client(), "greet.txt", true).await);

    assert_eq!(
        unusable.message(),
        "the model's answer cannot be used: it holds no JSON object"
    );
    assert!(unusable.hint().is_some());
    assert_eq!(rig.read("greet.txt"), "hello\n");
    let requests = rig.fake.requests();
    assert_eq!(requests.len(), 2);
    let correction = requests[1].messages.last().unwrap().text().into_owned();
    assert!(
        correction.contains("missing field `content`"),
        "{correction}"
    );

    let retried = Rig::piped();
    retried.write("greet.txt", "hello\n");
    retried.answers("Sure, here you go.");
    retried.answers(&plan("Greet the world", "hello world\n"));
    let code = edit_in(&retried, &retried.client(), "greet.txt", true)
        .await
        .unwrap();
    assert_eq!(code, ExitCode::SUCCESS);
    assert_eq!(retried.read("greet.txt"), "hello world\n");

    // Content that is there and empty is no file to write either.
    let emptied = Rig::piped();
    emptied.write("greet.txt", "hello\n");
    emptied.answers(&plan("Nothing to change", ""));
    emptied.answers(&plan("Nothing to change", " \n"));
    let unusable = failure(edit_in(&emptied, &emptied.client(), "greet.txt", true).await);
    assert_eq!(
        unusable.message(),
        "the model's answer cannot be used: its `content` is empty"
    );
    assert_eq!(emptied.read("greet.txt"), "hello\n");
}

#[tokio::test]
async fn a_file_with_a_credential_is_refused_before_anything_is_sent() {
    let rig = Rig::piped();
    rig.write(
        "deploy.env",
        format!("REGION=eu\nOPENAI_API_KEY={KEY}\nDEBUG=0\n"),
    );
    let client = rig.client().with_redactor(Redactor::new());

    let refused = failure(edit_in(&rig, &client, "deploy.env", true).await);

    assert_eq!(
        refused.message(),
        "deploy.env holds what looks like a credential on line 2, which is hidden from the model"
    );
    assert!(refused.hint().unwrap().contains("gpterminal code"));
    assert_eq!(rig.fake.requests().len(), 0, "nothing was sent");
    assert!(rig.read("deploy.env").contains(KEY));

    // Ordinary code that 3.x masked on its way out is sent as it is.
    let code = Rig::piped();
    code.write(
        "auth.go",
        "token := os.Getenv(\"X\")\npassword = readPassword()\n// author: someone\n",
    );
    code.answers(&plan("", "token := os.Getenv(\"Y\")\n"));
    let client = code.client().with_redactor(Redactor::new());
    let written = edit_in(&code, &client, "auth.go", true).await.unwrap();
    assert_eq!(written, ExitCode::SUCCESS);
    let (_, sent, _) = code.sent();
    assert!(sent.contains("password = readPassword()"), "{sent}");
    assert_eq!(code.read("auth.go"), "token := os.Getenv(\"Y\")\n");
}

#[tokio::test]
async fn content_that_carries_the_mask_is_never_written() {
    let rig = Rig::piped();
    rig.write("config.py", "KEY = None\n");
    // What comes back when the instruction held a key the model never saw.
    rig.answers(&plan("Set the key", &format!("KEY = \"{MASK}\"\n")));

    let refused = failure(edit_in(&rig, &rig.client(), "config.py", true).await);

    assert!(
        refused
            .message()
            .starts_with("the new content of config.py holds «REDACTED»"),
        "{}",
        refused.message()
    );
    assert_eq!(rig.read("config.py"), "KEY = None\n");

    // A file that documents the mask can be edited: it gains none.
    let documented = Rig::piped();
    documented.write("NOTES.md", format!("Secrets show as {MASK}.\n"));
    documented.answers(&plan("", &format!("Secrets are shown as {MASK}.\n")));
    let written = edit_in(&documented, &documented.client(), "NOTES.md", true)
        .await
        .unwrap();
    assert_eq!(written, ExitCode::SUCCESS);
    assert_eq!(
        documented.read("NOTES.md"),
        format!("Secrets are shown as {MASK}.\n")
    );
}

#[tokio::test]
async fn a_file_that_does_not_exist_is_created() {
    let rig = Rig::at_terminal(&[KeyCode::Char('y')]);
    rig.answers(&plan("Add a greeting", "hello world\n"));

    let code = edit_in(&rig, &rig.client(), "new/greet.txt", false)
        .await
        .unwrap();

    assert_eq!(code, ExitCode::SUCCESS);
    assert_eq!(rig.read("new/greet.txt"), "hello world\n");
    let (_, user, _) = rig.sent();
    assert!(
        user.ends_with("The file does not exist yet. Return the content it is to be created with.")
    );
    let err = rig.err();
    assert!(err.contains("Create new/greet.txt?  yes"), "{err}");
    assert!(err.ends_with("ok created new/greet.txt\n"), "{err}");
}

#[tokio::test]
async fn an_answer_that_changes_nothing_writes_nothing() {
    let rig = Rig::piped();
    rig.write("greet.txt", "hello\n");
    let before = fs::metadata(rig.path("greet.txt"))
        .unwrap()
        .modified()
        .unwrap();
    // The line end a model drops from the JSON string is no change.
    rig.answers(&plan("Nothing to do", "hello"));

    let code = edit_in(&rig, &rig.client(), "greet.txt", false)
        .await
        .unwrap();

    assert_eq!(code, ExitCode::SUCCESS);
    assert_eq!(rig.out(), "");
    assert_eq!(rig.err(), "· no changes to greet.txt\n");
    let after = fs::metadata(rig.path("greet.txt"))
        .unwrap()
        .modified()
        .unwrap();
    assert_eq!(before, after);
}

#[tokio::test]
async fn line_ends_and_the_byte_order_mark_of_the_file_are_kept() {
    let rig = Rig::piped();
    rig.write("win.txt", "\u{feff}one\r\ntwo\r\n");
    rig.answers(&plan("", "one\nTWO"));

    let code = edit_in(&rig, &rig.client(), "win.txt", true).await.unwrap();
    assert_eq!(code, ExitCode::SUCCESS);

    assert_eq!(rig.read("win.txt"), "\u{feff}one\r\nTWO\r\n");
    let (_, user, _) = rig.sent();
    assert!(!user.contains('\u{feff}'), "the mark is not sent");
    // One line changed, so one line is in the diff.
    assert_eq!(rig.out().matches("\n-").count(), 2, "{}", rig.out());
}

#[test]
fn only_a_file_that_is_all_crlf_gets_crlf_back() {
    assert_eq!(
        with_line_ends_of(Some("a\r\nb\r\n"), "a\nc\n".into()),
        "a\r\nc\r\n"
    );
    assert_eq!(
        with_line_ends_of(Some("a\r\nb\n"), "a\nc\n".into()),
        "a\nc\n"
    );
    assert_eq!(with_line_ends_of(Some("a\nb\n"), "a\nc".into()), "a\nc\n");
    assert_eq!(with_line_ends_of(Some("a\nb"), "a\nc".into()), "a\nc");
    assert_eq!(with_line_ends_of(Some("a\n"), String::new()), "");
    assert_eq!(with_line_ends_of(None, "a".into()), "a");
}

#[test]
fn a_file_without_a_last_line_end_gets_none_back() {
    // JSON files are often written without one.
    assert_eq!(
        with_line_ends_of(Some("{\n  \"a\": 1\n}"), "{\n  \"a\": 2\n}\n".into()),
        "{\n  \"a\": 2\n}"
    );
    assert_eq!(
        with_line_ends_of(Some("a\r\nb"), "a\r\nc\r\n".into()),
        "a\r\nc"
    );
    // Only one line end is taken; a blank last line the model added stays.
    assert_eq!(with_line_ends_of(Some("a\nb"), "a\nc\n\n".into()), "a\nc\n");
    // An empty file has no last line to go by.
    assert_eq!(with_line_ends_of(Some(""), "a\n".into()), "a\n");
}

#[tokio::test]
async fn with_standard_output_redirected_the_diff_is_shown_with_the_question() {
    let rig = Rig::redirected(&[KeyCode::Char('n')]);
    rig.write("t1.txt", "a\nb\n");
    rig.answers(&plan("Add c", "a\nb\nc\n"));

    let code = edit_in(&rig, &rig.client(), "t1.txt", false).await.unwrap();

    assert_eq!(code, ExitCode::FAILURE);
    assert!(rig.out().contains("\n+c\n"), "{}", rig.out());
    let err = rig.err();
    let diff_at = err.find("+c").expect("the diff on standard error");
    let question_at = err.find("Write the change to t1.txt?").unwrap();
    assert!(diff_at < question_at, "{err}");
    assert_eq!(rig.read("t1.txt"), "a\nb\n");
}

#[cfg(unix)]
#[tokio::test]
async fn a_link_is_named_in_the_question_and_replaced_not_written_through() {
    use std::os::unix::fs::symlink;

    let outside = tempfile::tempdir().unwrap();
    let real = outside.path().join("target.txt");
    fs::write(&real, "one\n").unwrap();

    let rig = Rig::at_terminal(&[KeyCode::Char('y')]);
    symlink(&real, rig.path("lnk.txt")).unwrap();
    rig.answers(&plan("Change it", "two\n"));
    let code = edit_in(&rig, &rig.client(), "lnk.txt", false)
        .await
        .unwrap();

    assert_eq!(code, ExitCode::SUCCESS);
    let err = rig.err();
    // The question and its record are wrapped at the terminal's width.
    let words = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        words(&err).contains(&format!(
            "lnk.txt is a link to {}. Replace the link with the changed file? yes",
            real.display()
        )),
        "{err}"
    );
    // So is the line that says what was done.
    assert!(
        err.contains("wrote lnk.txt, in place of the link to"),
        "{err}"
    );
    assert_eq!(fs::read_to_string(&real).unwrap(), "one\n");
    assert_eq!(rig.read("lnk.txt"), "two\n");
    assert!(
        !fs::symlink_metadata(rig.path("lnk.txt"))
            .unwrap()
            .is_symlink()
    );

    // With `--yes` as well.
    let rig = Rig::piped();
    symlink(&real, rig.path("lnk.txt")).unwrap();
    rig.answers(&plan("Change it", "three\n"));
    let code = edit_in(&rig, &rig.client(), "lnk.txt", true).await.unwrap();
    assert_eq!(code, ExitCode::SUCCESS);
    assert_eq!(fs::read_to_string(&real).unwrap(), "one\n");
    assert_eq!(rig.read("lnk.txt"), "three\n");
}

#[tokio::test]
async fn what_is_not_exact_text_is_refused_unsent() {
    let rig = Rig::piped();
    rig.write("latin1.txt", b"caf\xe9\n");
    rig.write("a.out", b"\x7fELF\0\0\x01");
    fs::create_dir(rig.path("src")).unwrap();

    let latin1 = failure(edit_in(&rig, &rig.client(), "latin1.txt", true).await);
    assert_eq!(latin1.message(), "latin1.txt is not UTF-8 text");
    let binary = failure(edit_in(&rig, &rig.client(), "a.out", true).await);
    assert_eq!(binary.message(), "a.out appears to be a binary file");
    let directory = failure(edit_in(&rig, &rig.client(), "src", true).await);
    assert_eq!(directory.message(), "src is a directory");

    assert_eq!(rig.fake.requests().len(), 0);
    assert_eq!(fs::read(rig.path("latin1.txt")).unwrap(), b"caf\xe9\n");
}

#[tokio::test]
async fn an_answer_cut_at_the_output_limit_says_what_to_do() {
    let rig = Rig::piped();
    rig.write("greet.txt", "hello\n");
    rig.fake.reply(
        Reply::new()
            .text("{\"summary\":\"x\",\"content\":\"hello wor")
            .stops_with(StopReason::MaxTokens),
    );

    let cut = failure(edit_in(&rig, &rig.client(), "greet.txt", true).await);

    assert_eq!(
        cut.message(),
        "the answer for greet.txt was cut off: the whole file has to fit into one answer"
    );
    assert_eq!(
        cut.hint(),
        Some("raise the limit with `gpterminal config set max_tokens <n>`")
    );
    assert_eq!(rig.read("greet.txt"), "hello\n");
    assert_eq!(
        rig.fake.requests().len(),
        1,
        "the same limit would cut it again"
    );
}

#[tokio::test]
async fn a_file_that_cannot_come_back_whole_is_refused_before_the_call() {
    let rig = Rig::configured("max_tokens: 100\n");
    rig.write("long.txt", "x".repeat(501));
    let refused = failure(edit_in(&rig, &rig.client(), "long.txt", true).await);
    assert_eq!(
        refused.message(),
        "long.txt is 501 characters long, more than an answer of 100 tokens holds"
    );
    assert!(refused.hint().unwrap().contains("max_tokens"));

    rig.write("fits.txt", "x".repeat(500));
    rig.answers(&plan("", "y"));
    let fits = edit_in(&rig, &rig.client(), "fits.txt", true)
        .await
        .unwrap();
    assert_eq!(fits, ExitCode::SUCCESS);

    let unlimited = Rig::piped();
    unlimited.write("huge.txt", "x".repeat(MAX_REWRITTEN_CHARS + 1));
    let refused = failure(edit_in(&unlimited, &unlimited.client(), "huge.txt", true).await);
    assert_eq!(
        refused.message(),
        "huge.txt is 200001 characters long, more than `edit` rewrites (200000)"
    );
    assert_eq!(unlimited.fake.requests().len(), 0);
}

#[tokio::test]
async fn an_empty_instruction_is_a_usage_error() {
    let rig = Rig::piped();
    let refused = edit(
        &rig.ctx,
        &rig.client(),
        rig.dir.path(),
        Path::new("a.txt"),
        "  ",
        true,
    )
    .await;
    assert_eq!(failure(refused).exit_code(), 2);
}

#[test]
fn a_diff_names_its_file_by_a_path_below_its_root() {
    assert_eq!(
        diff_name(Path::new("src/main.rs")),
        Path::new("src/main.rs")
    );
    assert_eq!(
        diff_name(Path::new("../other/a.txt")),
        Path::new("other/a.txt")
    );
    assert_eq!(diff_name(Path::new("/etc/hosts")), Path::new("etc/hosts"));
    assert_eq!(diff_name(Path::new("./a.txt")), Path::new("a.txt"));
}
