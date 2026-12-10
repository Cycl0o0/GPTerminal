//! `edit`, `review`, `commit`, `explain-diff`, `translate` and `read`, run
//! as a script runs them: no terminal, a provider that speaks the chat
//! completions wire format, and a working directory of the test's own.

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use gpterminal_exec::Program;
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use crate::support::{Finished, Sandbox, finish};

const KEY: &str = "sk-test-0123456789abcdefghij";

/// Answers each request with the next text of a script, as one streamed
/// chat completion.
struct Scripted(Mutex<VecDeque<String>>);

impl Respond for Scripted {
    fn respond(&self, _request: &Request) -> ResponseTemplate {
        let Some(text) = self.0.lock().expect("lock").pop_front() else {
            return ResponseTemplate::new(500).set_body_string("no answer scripted");
        };
        let piece =
            json!({"choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}]});
        let stop = json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]});
        ResponseTemplate::new(200).set_body_raw(
            format!("data: {piece}\n\ndata: {stop}\n\ndata: [DONE]\n\n"),
            "text/event-stream",
        )
    }
}

async fn provider(answers: &[&str]) -> MockServer {
    let server = MockServer::start().await;
    let script = answers.iter().map(|&answer| answer.to_owned()).collect();
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(Scripted(Mutex::new(script)))
        .mount(&server)
        .await;
    server
}

/// The bodies of the requests the provider received, oldest first.
async fn requests(server: &MockServer) -> Vec<Value> {
    server
        .received_requests()
        .await
        .expect("requests are recorded")
        .iter()
        .map(|request| serde_json::from_slice(&request.body).expect("a JSON body"))
        .collect()
}

/// The text of the user message of a request body.
fn user_text(body: &Value) -> &str {
    let messages = body["messages"].as_array().expect("messages");
    messages
        .iter()
        .rev()
        .find(|message| message["role"] == "user")
        .and_then(|message| message["content"].as_str())
        .expect("a user message with text")
}

/// A working directory beside the sandbox's state directory, so that what a
/// command writes to its own state is not mistaken for a write to the
/// project.
fn project(sandbox: &Sandbox) -> PathBuf {
    let dir = sandbox
        .config_dir()
        .parent()
        .expect("the sandbox directory")
        .join("project");
    fs::create_dir_all(&dir).expect("project directory");
    dir
}

/// The binary with `args` in `dir`, talking to `server`. A git it starts
/// reads neither the machine's nor the user's configuration.
fn command(
    sandbox: &Sandbox,
    server: &MockServer,
    dir: &Path,
    args: &[&str],
) -> assert_cmd::Command {
    let mut command = sandbox.run(args);
    command
        .current_dir(dir)
        .env("OPENAI_API_BASE_URL", format!("{}/v1", server.uri()))
        .env("OPENAI_API_KEY", KEY)
        .env("GIT_CONFIG_GLOBAL", null_device())
        .env("GIT_CONFIG_NOSYSTEM", "1");
    command
}

fn null_device() -> &'static str {
    if cfg!(windows) { "NUL" } else { "/dev/null" }
}

/// Runs the binary off the async threads, which the mock server needs.
async fn run(mut command: assert_cmd::Command) -> Finished {
    tokio::task::spawn_blocking(move || finish(&mut command))
        .await
        .expect("the run does not panic")
}

/// Runs git in `dir`, with an identity of the test's own, and returns what
/// it printed.
fn git(dir: &Path, args: &[&str]) -> String {
    let ran = Program::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", null_device())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output_blocking()
        .expect("git runs");
    assert!(ran.success(), "git {args:?}: {}", ran.stderr_text());
    ran.stdout_text()
}

/// Makes `dir` a repository with one commit, whose own configuration names
/// the committer: the binary's `git commit` has no other source for it.
fn repository(dir: &Path) {
    git(dir, &["init", "--quiet", "--initial-branch=main"]);
    git(dir, &["config", "user.name", "Test"]);
    git(dir, &["config", "user.email", "test@example.com"]);
    fs::write(dir.join("notes.txt"), "one\ntwo\n").expect("write");
    git(dir, &["add", "notes.txt"]);
    git(dir, &["commit", "--quiet", "-m", "first"]);
}

/// Every file below `root` with its content and the time it was last
/// written, and every directory.
fn snapshot(root: &Path) -> BTreeMap<PathBuf, Option<(Vec<u8>, SystemTime)>> {
    let mut found = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).expect("list") {
            let path = entry.expect("entry").path();
            let meta = fs::symlink_metadata(&path).expect("stat");
            if meta.is_dir() {
                found.insert(path.clone(), None);
                pending.push(path);
            } else {
                let content = fs::read(&path).expect("read");
                found.insert(path, Some((content, meta.modified().expect("time"))));
            }
        }
    }
    found
}

#[tokio::test(flavor = "multi_thread")]
async fn review_prints_the_answer_alone_and_changes_nothing_in_the_repository() {
    let server = provider(&[
        "## Findings\n\nNone.",
        "Staged looks fine.",
        "The file is fine.",
    ])
    .await;
    let sandbox = Sandbox::new();
    let dir = project(&sandbox);
    repository(&dir);
    // A committed file that only looks touched (a plain `git diff` rewrites
    // the index for it), a staged change, an unstaged one, an unknown file.
    fs::File::options()
        .write(true)
        .open(dir.join("notes.txt"))
        .expect("open")
        .set_modified(SystemTime::now() + Duration::from_secs(5))
        .expect("set the time");
    fs::write(dir.join("staged.txt"), "staged\n").expect("write");
    git(&dir, &["add", "staged.txt"]);
    fs::write(dir.join("tracked.txt"), "a\n").expect("write");
    git(&dir, &["add", "--intent-to-add", "tracked.txt"]);
    fs::write(dir.join("unknown.txt"), "new\n").expect("write");
    let before = snapshot(&dir);

    let unstaged = run(command(&sandbox, &server, &dir, &["review"])).await;
    assert_eq!(unstaged.stderr, "");
    assert_eq!(unstaged.stdout, "## Findings\n\nNone.\n");
    assert_eq!(unstaged.code, Some(0));
    let staged = run(command(&sandbox, &server, &dir, &["review", "--staged"])).await;
    assert_eq!(
        (staged.code, staged.stdout.as_str()),
        (Some(0), "Staged looks fine.\n")
    );
    // A file named wins over `--staged`, as in 3.x.
    let file = run(command(
        &sandbox,
        &server,
        &dir,
        &["review", "unknown.txt", "--staged"],
    ))
    .await;
    assert_eq!(
        (file.code, file.stdout.as_str()),
        (Some(0), "The file is fine.\n")
    );

    assert_eq!(
        snapshot(&dir),
        before,
        "the repository is byte for byte the same"
    );

    let sent = requests(&server).await;
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[0]["stream"], true);
    assert_eq!(sent[0]["messages"][0]["role"], "system");
    let unstaged = user_text(&sent[0]);
    assert!(
        unstaged.starts_with("Review this working tree diff"),
        "{unstaged}"
    );
    assert!(unstaged.contains("+++ b/tracked.txt"), "{unstaged}");
    assert!(!unstaged.contains("notes.txt") && !unstaged.contains("staged.txt"));
    assert!(user_text(&sent[1]).contains("+++ b/staged.txt"));
    assert!(user_text(&sent[2]).contains("File: unknown.txt\n\n```text\nnew\n```"));
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_to_review_fails_before_the_provider_is_asked() {
    let server = provider(&[]).await;
    let sandbox = Sandbox::new();
    let dir = project(&sandbox);
    let outside = run(command(&sandbox, &server, &dir, &["review"])).await;
    assert_eq!(outside.code, Some(1));
    assert_eq!(outside.stderr, "Error: not inside a git repository\n");

    repository(&dir);
    let clean = run(command(&sandbox, &server, &dir, &["review"])).await;
    assert_eq!(clean.code, Some(1));
    assert_eq!(clean.stdout, "");
    assert!(
        clean
            .stderr
            .starts_with("Error: no working tree diff to review\n  hint: "),
        "{}",
        clean.stderr
    );
    let explained = run(command(
        &sandbox,
        &server,
        &dir,
        &["explain-diff", "--staged"],
    ))
    .await;
    assert!(
        explained
            .stderr
            .starts_with("Error: no staged diff to explain\n"),
        "{}",
        explained.stderr
    );
    let committed = run(command(&sandbox, &server, &dir, &["commit"])).await;
    assert!(
        committed
            .stderr
            .starts_with("Error: no staged diff to generate a commit message from\n"),
        "{}",
        committed.stderr
    );
    assert_eq!(requests(&server).await.len(), 0);

    // 3.x called a machine without git "not inside a git repository".
    let empty = dir.join("no-tools");
    fs::create_dir(&empty).expect("create");
    let mut without_git = command(&sandbox, &server, &dir, &["commit"]);
    without_git.env("PATH", &empty);
    let without_git = run(without_git).await;
    assert_eq!(without_git.code, Some(1));
    assert_eq!(
        without_git.stderr,
        "Error: git: command not found\n  hint: install git or add it to PATH\n"
    );
}

/// Starts the binary with `args` in `dir` and its three streams piped, so
/// that standard input stays open for as long as the test holds it.
#[cfg(unix)]
fn start(
    sandbox: &Sandbox,
    server: &MockServer,
    dir: &Path,
    args: &[&str],
) -> gpterminal_exec::PipedChild {
    let (set, removed) = sandbox.environment();
    let mut program = Program::new(env!("CARGO_BIN_EXE_gpterminal"))
        .args(args)
        .current_dir(dir);
    for name in removed {
        program = program.env_remove(name);
    }
    program
        .envs(set)
        .env("OPENAI_API_BASE_URL", format!("{}/v1", server.uri()))
        .env("OPENAI_API_KEY", KEY)
        .env("GIT_CONFIG_GLOBAL", null_device())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .spawn_piped()
        .expect("start the binary")
}

/// Waits for the binary to end and returns its status and what it printed.
#[cfg(unix)]
async fn finished(mut child: gpterminal_exec::PipedChild) -> (Option<i32>, String, String) {
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let mut stderr = child.stderr.take().expect("stderr is piped");
    let exit = tokio::time::timeout(Duration::from_secs(60), child.wait())
        .await
        .expect("the binary ends")
        .expect("wait for the binary");
    let (mut printed, mut reported) = (String::new(), String::new());
    tokio::io::AsyncReadExt::read_to_string(&mut stdout, &mut printed)
        .await
        .expect("read stdout");
    tokio::io::AsyncReadExt::read_to_string(&mut stderr, &mut reported)
        .await
        .expect("read stderr");
    (exit.code, printed, reported)
}

/// 3.x read standard input to its end before it looked at its arguments: a
/// parent that kept the pipe open (an editor task, an agent) hung it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_file_argument_is_reviewed_while_standard_input_stays_open_and_silent() {
    let server = provider(&["Looks fine."]).await;
    let sandbox = Sandbox::new();
    let dir = project(&sandbox);
    fs::write(dir.join("a.rs"), "fn main() {}\n").expect("write");

    let mut child = start(&sandbox, &server, &dir, &["review", "a.rs"]);
    // Held open, and nothing is ever written to it.
    let silent = child.stdin.take().expect("stdin is piped");
    let (code, printed, reported) = finished(child).await;
    drop(silent);

    assert_eq!(reported, "");
    assert_eq!(code, Some(0));
    assert_eq!(printed, "Looks fine.\n");
}

/// Without an argument that names the input, standard input is the input
/// and has to end first. A parent that keeps it open is told what the
/// command is waiting for, and the diff is reviewed once it lets go.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_review_that_waits_for_standard_input_says_so() {
    use tokio::io::AsyncBufReadExt;

    let server = provider(&["Looks fine."]).await;
    let sandbox = Sandbox::new();
    let dir = project(&sandbox);
    repository(&dir);
    fs::write(dir.join("notes.txt"), "one\n").expect("write");

    let mut child = start(&sandbox, &server, &dir, &["review"]);
    let silent = child.stdin.take().expect("stdin is piped");
    let mut stderr = tokio::io::BufReader::new(child.stderr.take().expect("stderr is piped"));
    let mut said = String::new();
    tokio::time::timeout(Duration::from_secs(60), stderr.read_line(&mut said))
        .await
        .expect("the wait is mentioned")
        .expect("read stderr");
    assert_eq!(
        said,
        "- waiting for standard input to end; close it, or name what to read on the command line\n"
    );
    assert!(
        requests(&server).await.is_empty(),
        "nothing is sent meanwhile"
    );

    drop(silent);
    child.stderr = Some(stderr.into_inner());
    let (code, printed, reported) = finished(child).await;
    assert_eq!(reported, "");
    assert_eq!(code, Some(0));
    assert_eq!(printed, "Looks fine.\n");
    let sent = requests(&server).await;
    assert!(user_text(&sent[0]).starts_with("Review this working tree diff"));
}

#[tokio::test(flavor = "multi_thread")]
async fn read_takes_the_file_it_is_given_and_standard_input_only_without_one() {
    let server = provider(&["The disk was full.", "Two lines.", "A summary."]).await;
    let sandbox = Sandbox::new();
    let dir = project(&sandbox);
    fs::write(dir.join("app.log"), "failed: disk full\n").expect("write");

    // 3.x analysed the piped text here and asked it "app.log what failed".
    let mut named = command(
        &sandbox,
        &server,
        &dir,
        &["read", "app.log", "what", "failed"],
    );
    named.write_stdin("piped words\n");
    let named = run(named).await;
    assert_eq!(named.stderr, "");
    assert_eq!(
        (named.code, named.stdout.as_str()),
        (Some(0), "The disk was full.\n")
    );

    let mut piped = command(&sandbox, &server, &dir, &["read", "how", "many", "lines"]);
    piped.write_stdin("first\nsecond\n");
    let piped = run(piped).await;
    assert_eq!(
        (piped.code, piped.stdout.as_str()),
        (Some(0), "Two lines.\n")
    );

    // A file needs no question.
    let summary = run(command(&sandbox, &server, &dir, &["read", "app.log"])).await;
    assert_eq!(
        (summary.code, summary.stdout.as_str()),
        (Some(0), "A summary.\n")
    );

    let sent = requests(&server).await;
    assert_eq!(
        user_text(&sent[0]),
        "File: app.log\n\n```\nfailed: disk full\n```\n\nQuestion: what failed"
    );
    assert_eq!(
        user_text(&sent[1]),
        "File: stdin\n\n```\nfirst\nsecond\n```\n\nQuestion: how many lines"
    );
    assert!(user_text(&sent[2]).ends_with("Question: Summarize and analyze this content."));
}

#[tokio::test(flavor = "multi_thread")]
async fn read_without_anything_to_read_says_so() {
    let server = provider(&[]).await;
    let sandbox = Sandbox::new();
    let dir = project(&sandbox);

    let missing = run(command(
        &sandbox,
        &server,
        &dir,
        &["read", "b.log", "what failed"],
    ))
    .await;
    // Standard input is not a terminal here, and a missing file still is
    // not taken for words of a question about it.
    assert_eq!(missing.code, Some(1));
    assert_eq!(
        missing.stderr,
        "Error: b.log does not exist\n  hint: to ask about the piped input, put `-` before the \
         question\n"
    );
    let nothing = run(command(&sandbox, &server, &dir, &["read"])).await;
    assert_eq!(nothing.code, Some(1));
    assert_eq!(nothing.stderr, "Error: nothing was piped in\n");

    fs::write(dir.join("a.out"), b"\x7fELF\0\0\x01").expect("write");
    let binary = run(command(
        &sandbox,
        &server,
        &dir,
        &["read", "a.out", "what is this"],
    ))
    .await;
    assert_eq!(binary.code, Some(1));
    assert!(
        binary
            .stderr
            .starts_with("Error: unsupported binary file format: a.out (.out)\n  hint: "),
        "{}",
        binary.stderr
    );
    assert_eq!(requests(&server).await.len(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn read_sends_an_image_with_the_question() {
    let server = provider(&["A screenshot."]).await;
    let sandbox = Sandbox::new();
    let dir = project(&sandbox);
    fs::write(dir.join("shot.png"), b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR").expect("write");

    let described = run(command(
        &sandbox,
        &server,
        &dir,
        &["read", "shot.png", "describe it"],
    ))
    .await;
    assert_eq!(described.stderr, "");
    assert_eq!(described.stdout, "A screenshot.\n");

    let sent = requests(&server).await;
    let parts = sent[0]["messages"][1]["content"]
        .as_array()
        .expect("text and image parts");
    assert_eq!(parts[0]["text"], "File: shot.png\n\ndescribe it");
    let image = parts[1]["image_url"]["url"].as_str().expect("a data URL");
    assert!(image.starts_with("data:image/png;base64,"), "{image}");
}

/// Stand-ins for the PDF extractors, each a script that says what it was
/// told to.
#[cfg(unix)]
fn extractor(dir: &Path, name: &str, script: &str) {
    use std::os::unix::fs::PermissionsExt;

    fs::create_dir_all(dir).expect("tools directory");
    let tool = dir.join(name);
    fs::write(&tool, format!("#!/bin/sh\n{script}\n")).expect("write the tool");
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).expect("make it runnable");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn read_tells_a_missing_pdf_extractor_from_one_that_failed() {
    let server = provider(&["It is an invoice.", "Still an invoice."]).await;
    let sandbox = Sandbox::new();
    let dir = project(&sandbox);
    fs::write(dir.join("doc.pdf"), "%PDF-1.4\n%stand-in\n").expect("write");
    let tools = dir.join("tools");
    // The tools directory is all of PATH: whatever extractor this machine
    // has installed is out of reach.
    let reading = |question: &'static str| {
        let mut command = command(&sandbox, &server, &dir, &["read", "doc.pdf", question]);
        command.env("PATH", &tools);
        run(command)
    };

    fs::create_dir_all(&tools).expect("tools directory");
    let none = reading("what is it").await;
    assert_eq!(none.code, Some(1));
    assert_eq!(
        none.stderr,
        "Error: no PDF text extractor found (tried pdftotext, mutool)\n  \
         hint: install poppler, which provides pdftotext, or mupdf, which provides mutool\n"
    );

    // 3.x told the user to install the tool that had just failed.
    extractor(
        &tools,
        "pdftotext",
        "echo 'Syntax Error: broken xref table' >&2\nexit 1",
    );
    let failed = reading("what is it").await;
    assert_eq!(failed.code, Some(1));
    assert_eq!(
        failed.stderr,
        "Error: cannot extract the text of doc.pdf: pdftotext: Syntax Error: broken xref table\n"
    );

    // The second extractor is tried when the first fails.
    extractor(&tools, "mutool", "echo 'Invoice 42'");
    let second = reading("what is it").await;
    assert_eq!(
        (second.code, second.stdout.as_str()),
        (Some(0), "It is an invoice.\n")
    );

    extractor(&tools, "pdftotext", "echo \"Invoice 42 via $1 $3\"");
    let first = reading("and now").await;
    assert_eq!(
        (first.code, first.stdout.as_str()),
        (Some(0), "Still an invoice.\n")
    );

    let sent = requests(&server).await;
    assert_eq!(
        user_text(&sent[0]),
        "File: doc.pdf (PDF document)\n\n```\nInvoice 42\n```\n\nQuestion: what is it"
    );
    assert!(
        user_text(&sent[1]).contains("```\nInvoice 42 via -layout -\n```"),
        "{}",
        user_text(&sent[1])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn edit_writes_only_with_a_yes_and_never_on_the_end_of_input() {
    let plan = json!({"summary": "Greet the world", "content": "hello world\n"}).to_string();
    let server = provider(&[&plan, &plan]).await;
    let sandbox = Sandbox::new();
    let dir = project(&sandbox);
    fs::write(dir.join("greet.txt"), "hello\n").expect("write");

    // 3.x took the end of input for a yes: this wrote the file.
    let unasked = run(command(
        &sandbox,
        &server,
        &dir,
        &["edit", "greet.txt", "greet", "the", "world"],
    ))
    .await;
    assert_eq!(unasked.code, Some(1));
    assert_eq!(
        unasked.stdout,
        "diff --git a/greet.txt b/greet.txt\n--- a/greet.txt\n+++ b/greet.txt\n\
         @@ -1 +1 @@\n-hello\n+hello world\n"
    );
    assert_eq!(
        unasked.stderr,
        "Greet the world\n  Write the change to greet.txt?  no (no terminal to ask on)\n\
         Error: left greet.txt unchanged\n  \
         hint: pass `--yes` to write without being asked\n"
    );
    assert_eq!(
        fs::read_to_string(dir.join("greet.txt")).expect("read"),
        "hello\n"
    );

    let written = run(command(
        &sandbox,
        &server,
        &dir,
        &["edit", "--yes", "greet.txt", "greet the world"],
    ))
    .await;
    assert_eq!(written.code, Some(0), "{}", written.stderr);
    assert_eq!(written.stderr, "Greet the world\nok wrote greet.txt\n");
    assert_eq!(
        fs::read_to_string(dir.join("greet.txt")).expect("read"),
        "hello world\n"
    );

    let sent = requests(&server).await;
    assert_eq!(sent[0]["response_format"]["type"], "json_object");
    assert_eq!(
        user_text(&sent[0]),
        "Target file: greet.txt\n\nInstruction:\ngreet the world\n\nCurrent content:\n```text\nhello\n```"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn edit_refuses_a_file_with_a_credential_before_sending_it() {
    let server = provider(&[]).await;
    let sandbox = Sandbox::new();
    let dir = project(&sandbox);
    let secret = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
    fs::write(
        dir.join("ci.env"),
        format!("REGION=eu\nGITHUB_TOKEN={secret}\n"),
    )
    .expect("write");

    let refused = run(command(
        &sandbox,
        &server,
        &dir,
        &["edit", "--yes", "ci.env", "add DEBUG=1"],
    ))
    .await;

    assert_eq!(refused.code, Some(1));
    assert!(
        refused.stderr.starts_with(
            "Error: ci.env holds what looks like a credential on line 2, which is hidden from the model\n"
        ),
        "{}",
        refused.stderr
    );
    assert!(!refused.stderr.contains(secret));
    assert_eq!(requests(&server).await.len(), 0);
    assert!(
        fs::read_to_string(dir.join("ci.env"))
            .expect("read")
            .contains(secret)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn commit_prints_the_message_alone_and_commits_only_when_told_to() {
    let server = provider(&[
        "```\nAdd a third note\n```",
        "Add a third note",
        "Add a third note",
    ])
    .await;
    let sandbox = Sandbox::new();
    let dir = project(&sandbox);
    repository(&dir);
    fs::write(dir.join("notes.txt"), "one\ntwo\nthree\n").expect("write");
    git(&dir, &["add", "notes.txt"]);

    // Usable as `git commit -m "$(gpterminal commit)"`: 3.x wrote its
    // progress text to standard output as well.
    let message = run(command(&sandbox, &server, &dir, &["commit"])).await;
    assert_eq!(message.stderr, "");
    assert_eq!(
        (message.code, message.stdout.as_str()),
        (Some(0), "Add a third note\n")
    );

    // 3.x took the end of input for a yes: this created the commit.
    let unasked = run(command(&sandbox, &server, &dir, &["commit", "--apply"])).await;
    assert_eq!(unasked.code, Some(1));
    assert_eq!(unasked.stdout, "Add a third note\n");
    assert!(
        unasked.stderr.ends_with(
            "Error: no commit was created\n  hint: pass `--yes` to commit without being asked\n"
        ),
        "{}",
        unasked.stderr
    );
    assert_eq!(git(&dir, &["log", "--format=%s"]), "first\n");

    let applied = run(command(
        &sandbox,
        &server,
        &dir,
        &["commit", "--apply", "--yes"],
    ))
    .await;
    assert_eq!(applied.code, Some(0), "{}", applied.stderr);
    assert!(
        applied.stdout.starts_with("Add a third note\n"),
        "{}",
        applied.stdout
    );
    assert_eq!(
        git(&dir, &["log", "--format=%s"]),
        "Add a third note\nfirst\n"
    );
    assert_eq!(git(&dir, &["status", "--porcelain"]), "");

    let sent = requests(&server).await;
    assert!(user_text(&sent[0]).starts_with("Generate a commit message for this staged diff."));
    assert!(user_text(&sent[0]).contains("+three"));
}

#[tokio::test(flavor = "multi_thread")]
async fn explain_diff_takes_a_piped_diff_or_the_one_the_arguments_name() {
    let server = provider(&["It adds a line.", "It changes notes.", "It adds it again."]).await;
    let sandbox = Sandbox::new();
    let dir = project(&sandbox);
    repository(&dir);
    fs::write(dir.join("notes.txt"), "one\n").expect("write");

    let mut piped = command(&sandbox, &server, &dir, &["explain-diff"]);
    piped.write_stdin("diff --git a/x b/x\n+added\n");
    let piped = run(piped).await;
    assert_eq!(piped.stderr, "");
    assert_eq!(
        (piped.code, piped.stdout.as_str()),
        (Some(0), "It adds a line.\n")
    );

    // Paths on the command line name the diff; what is piped is not read.
    let mut named = command(&sandbox, &server, &dir, &["explain-diff", "notes.txt"]);
    named.write_stdin("diff --git a/x b/x\n+added\n");
    let named = run(named).await;
    assert_eq!(
        (named.code, named.stdout.as_str()),
        (Some(0), "It changes notes.\n")
    );

    // `--staged` does not: a piped diff wins over it, as in 3.x, although
    // nothing is staged.
    let mut staged = command(&sandbox, &server, &dir, &["explain-diff", "--staged"]);
    staged.write_stdin("diff --git a/x b/x\n+added\n");
    let staged = run(staged).await;
    assert_eq!(
        (staged.code, staged.stdout.as_str()),
        (Some(0), "It adds it again.\n")
    );

    let sent = requests(&server).await;
    assert_eq!(
        user_text(&sent[0]),
        "Explain this piped git diff.\n\n```diff\ndiff --git a/x b/x\n+added\n```"
    );
    assert_eq!(user_text(&sent[2]), user_text(&sent[0]));
    let named = user_text(&sent[1]);
    assert!(
        named.starts_with("Explain this working tree git diff."),
        "{named}"
    );
    assert!(
        named.contains("-two") && !named.contains("+added"),
        "{named}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn translate_prints_the_code_and_writes_beside_the_source_when_told_to() {
    let go = "package main\n\nfunc main() {\n\tprintln(\"hi\")\n}\n";
    let translation = json!({
        "source_lang": "Python", "target_lang": "Go", "summary": "Translate the greeter",
        "content": go, "filename": "../../escape/main.go",
    })
    .to_string();
    let server = provider(&[&translation, &translation]).await;
    let sandbox = Sandbox::new();
    let dir = project(&sandbox);
    fs::create_dir(dir.join("src")).expect("create");
    fs::write(dir.join("src/main.py"), "print('hi')\n").expect("write");

    // Into a pipe: the code is the output, and no file is asked about.
    let printed = run(command(
        &sandbox,
        &server,
        &dir,
        &["translate", "src/main.py", "go"],
    ))
    .await;
    assert_eq!(printed.code, Some(0), "{}", printed.stderr);
    assert_eq!(printed.stdout, go);
    assert_eq!(printed.stderr, "Translate the greeter\nPython to Go\n");
    assert!(!dir.join("src/main.go").exists());

    // 3.x wrote the model's path as it came, outside the directory.
    let written = run(command(
        &sandbox,
        &server,
        &dir,
        &["translate", "src/main.py", "go", "--yes"],
    ))
    .await;
    assert_eq!(written.code, Some(0), "{}", written.stderr);
    let beside_the_source = Path::new("src").join("main.go");
    assert!(
        written
            .stderr
            .ends_with(&format!("ok wrote {}\n", beside_the_source.display())),
        "{}",
        written.stderr
    );
    assert_eq!(
        fs::read_to_string(dir.join("src/main.go")).expect("read"),
        go
    );
    assert!(!dir.parent().expect("parent").join("escape").exists());

    let sent = requests(&server).await;
    assert_eq!(
        user_text(&sent[0]),
        "Source file: src/main.py\nTarget language: go\n\nSource code:\n```\nprint('hi')\n```"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_provider_error_is_reported_once_with_its_status() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "error": {"message": "Incorrect API key provided", "code": "invalid_api_key"},
        })))
        .mount(&server)
        .await;
    let sandbox = Sandbox::new();
    let dir = project(&sandbox);
    fs::write(dir.join("a.rs"), "fn main() {}\n").expect("write");

    let failed = run(command(&sandbox, &server, &dir, &["review", "a.rs"])).await;

    assert_eq!(failed.code, Some(1));
    assert_eq!(failed.stdout, "");
    assert!(failed.stderr.starts_with("Error: "), "{}", failed.stderr);
    assert!(failed.stderr.contains("401"), "{}", failed.stderr);
    assert!(!failed.stderr.contains(KEY));
    assert_eq!(
        failed.stderr.matches("Error: ").count(),
        1,
        "{}",
        failed.stderr
    );
}
