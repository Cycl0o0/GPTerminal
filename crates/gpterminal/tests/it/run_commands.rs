//! `suggest`, `vibe`, `run`, `fix`, `risk` and `gptdo` as a script runs
//! them: no terminal, a provider that answers from a script.
//!
//! The commands the scripted provider proposes are POSIX ones, run through
//! `sh` and judged by the POSIX policy. On Windows the interpreter is
//! PowerShell or cmd whatever `$SHELL` says, so these tests are Unix-only.

#![cfg(unix)]

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

use gpterminal_exec::{PipedChild, Program};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use crate::support::{Finished, Sandbox, finish};

const KEY: &str = "sk-test-0123456789abcdefghij";

/// Answers each chat request with the next reply, in the streaming form of
/// the Chat Completions API. A request past the script is refused in a way
/// the client does not retry.
struct Script(Mutex<VecDeque<String>>);

impl Respond for Script {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        match self.0.lock().unwrap().pop_front() {
            Some(reply) => {
                let chunk = json!({
                    "choices": [{"index": 0, "delta": {"content": reply}, "finish_reason": "stop"}],
                });
                ResponseTemplate::new(200).set_body_raw(
                    format!("data: {chunk}\n\ndata: [DONE]\n\n"),
                    "text/event-stream",
                )
            }
            None => ResponseTemplate::new(400).set_body_json(json!({
                "error": {"message": "the script has no further reply"},
            })),
        }
    }
}

async fn provider(replies: &[&str]) -> MockServer {
    let server = MockServer::start().await;
    let script = Script(Mutex::new(
        replies.iter().map(|reply| reply.to_string()).collect(),
    ));
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(script)
        .mount(&server)
        .await;
    server
}

fn proposing(command: &str) -> String {
    json!({ "command": command, "explanation": "does it" }).to_string()
}

/// The binary with `args`, talking to `server`, with `sh` as the shell.
fn against(sandbox: &Sandbox, server: &MockServer, args: &[&str]) -> assert_cmd::Command {
    let mut command = sandbox.run(args);
    command
        .env("OPENAI_API_BASE_URL", format!("{}/v1", server.uri()))
        .env("OPENAI_API_KEY", KEY)
        .env("SHELL", "/bin/sh");
    command
}

async fn run(mut command: assert_cmd::Command) -> Finished {
    tokio::task::spawn_blocking(move || finish(&mut command))
        .await
        .expect("the run does not panic")
}

/// The binary started with `args` against `server`, its three streams
/// piped: for a run that is signalled, or fed, while it is under way.
fn started(sandbox: &Sandbox, server: &MockServer, args: &[&str]) -> PipedChild {
    let (set, removed) = sandbox.environment();
    let mut program = Program::new(env!("CARGO_BIN_EXE_gpterminal")).args(args);
    for name in removed {
        program = program.env_remove(name);
    }
    program
        .envs(set)
        .env("OPENAI_API_BASE_URL", format!("{}/v1", server.uri()))
        .env("OPENAI_API_KEY", KEY)
        .env("SHELL", "/bin/sh")
        .current_dir(
            sandbox
                .config_dir()
                .parent()
                .expect("the sandbox directory"),
        )
        .spawn_piped()
        .expect("start the binary")
}

/// How `child` ended and what it had printed on standard output.
async fn ended(mut child: PipedChild) -> (Option<i32>, String) {
    let exit = tokio::time::timeout(Duration::from_secs(30), child.wait())
        .await
        .expect("the process ends promptly")
        .expect("wait for the binary");
    let mut printed = String::new();
    child
        .stdout
        .take()
        .expect("stdout is piped")
        .read_to_string(&mut printed)
        .await
        .expect("read stdout");
    (exit.code, printed)
}

/// The text of the last message of every request `server` received.
async fn questions(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|request| {
            let body: Value = request.body_json().unwrap();
            let last = body["messages"].as_array().unwrap().last().unwrap();
            last["content"].as_str().unwrap_or_default().to_owned()
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn suggest_prints_the_finished_line_and_nothing_else() {
    let server = provider(&[
        r#"{"command": "git status --short"}"#,
        r#"Here it is: {"command": "ls --help"}"#,
    ])
    .await;
    let sandbox = Sandbox::new();

    let finished = run(against(
        &sandbox,
        &server,
        &["suggest", "git stauts --short"],
    ))
    .await;
    assert_eq!(finished.code, Some(0), "{}", finished.stderr);
    assert_eq!(finished.stdout, "git status --short\n");
    assert_eq!(finished.stderr, "");

    // The buffer is data, dashes included: 3.x printed its help text into
    // the edit buffer for this one.
    let dashed = run(against(&sandbox, &server, &["suggest", "--help"])).await;
    assert_eq!(dashed.stdout, "ls --help\n", "{}", dashed.stderr);
    let asked = questions(&server).await;
    assert!(asked[1].contains("--help"), "{}", asked[1]);

    let empty = run(against(&sandbox, &server, &["suggest", "  "])).await;
    assert_eq!((empty.code, empty.stdout.as_str()), (Some(0), ""));
    assert_eq!(
        questions(&server).await.len(),
        2,
        "nothing was asked for it"
    );

    // The script is spent: the failure goes to standard error alone.
    let failed = run(against(&sandbox, &server, &["suggest", "ls"])).await;
    assert_eq!(failed.code, Some(1));
    assert_eq!(failed.stdout, "");
    assert!(failed.stderr.starts_with("Error: "), "{}", failed.stderr);
}

#[tokio::test(flavor = "multi_thread")]
async fn vibe_prints_the_command_into_a_pipe_and_runs_it_only_with_yes() {
    let sandbox = Sandbox::new();
    let marker = sandbox.config_dir().with_file_name("ran");
    let touch = format!("touch {}", marker.display());
    // Denied for the second command, and without effect if the denial were
    // ever lost: the first would then leave its mark.
    let denied_marker = sandbox.config_dir().with_file_name("denied-ran");
    let denied = format!(
        "touch {}; mkfs.ext4 /nonexistent-device",
        denied_marker.display()
    );
    let server = provider(&[
        &proposing(&touch),
        &proposing("echo hi; exit 4"),
        &proposing("wc -l"),
        &proposing(&denied),
    ])
    .await;

    let printed = run(against(&sandbox, &server, &["vibe", "leave", "a", "mark"])).await;
    assert_eq!(printed.code, Some(0), "{}", printed.stderr);
    assert_eq!(printed.stdout, format!("{touch}\n"));
    assert!(!marker.exists(), "printing is all that happens in a pipe");
    assert!(questions(&server).await[0].contains("leave a mark"));

    let ran = run(against(&sandbox, &server, &["vibe", "--yes", "say hi"])).await;
    assert_eq!(ran.code, Some(4), "the status of the command");
    assert_eq!(ran.stdout, "echo hi; exit 4\nhi\n");
    assert!(ran.stderr.contains("x exit status 4"), "{}", ran.stderr);

    // Piped input is shown to the model and read by the command.
    let mut counting = against(&sandbox, &server, &["vibe", "-y", "count the lines"]);
    counting.write_stdin("one\ntwo\nthree\n");
    let counted = run(counting).await;
    assert_eq!(counted.code, Some(0), "{}", counted.stderr);
    assert_eq!(counted.stdout.replace(' ', ""), "wc-l\n3\n");
    let asked = &questions(&server).await[2];
    assert!(asked.contains("Attached input") && asked.contains("one\ntwo\nthree"));

    let denied = run(against(&sandbox, &server, &["vibe", "-y", "wipe the disk"])).await;
    assert_eq!(denied.code, Some(1));
    assert_eq!(denied.stdout, "");
    assert!(denied.stderr.contains("blocked"), "{}", denied.stderr);
    assert!(
        !denied_marker.exists(),
        "`--yes` does not run what is denied"
    );

    let nothing = run(against(&sandbox, &server, &["vibe"])).await;
    assert_eq!(nothing.code, Some(2), "{}", nothing.stderr);
    assert!(nothing.stderr.contains("no description given"));
}

#[tokio::test(flavor = "multi_thread")]
async fn vibe_says_what_it_waits_for_when_standard_input_stays_open() {
    let server = provider(&[&proposing("echo hi")]).await;
    let sandbox = Sandbox::new();
    let mut child = started(&sandbox, &server, &["vibe", "say", "hi"]);
    // A pipe nobody writes to and nobody closes, as a cron job or a CI step
    // hands one down.
    let input = child.stdin.take().expect("stdin is piped");
    let mut stderr = BufReader::new(child.stderr.take().expect("stderr is piped"));
    let mut said = String::new();
    tokio::time::timeout(Duration::from_secs(30), stderr.read_line(&mut said))
        .await
        .expect("the wait is explained")
        .expect("read stderr");
    assert_eq!(
        said,
        "- waiting for standard input to end; add `< /dev/null` if nothing is piped in\n"
    );
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "the description alone is not sent while input may still come"
    );

    drop(input);
    let (code, stdout) = ended(child).await;
    assert_eq!(code, Some(0));
    assert_eq!(stdout, "echo hi\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn run_corrects_a_failed_command_once_and_exits_with_the_last_status() {
    let server = provider(&[
        &proposing("echo first; echo broken pipe dream >&2; exit 2"),
        &proposing("echo second; exit 5"),
        &proposing("true"),
    ])
    .await;
    let sandbox = Sandbox::new();

    let corrected = run(against(&sandbox, &server, &["run", "--yes", "do", "it"])).await;
    assert_eq!(corrected.code, Some(5));
    assert_eq!(corrected.stdout, "first\nbroken pipe dream\nsecond\n");
    assert!(corrected.stderr.contains("$ echo second; exit 5"));
    let asked = questions(&server).await;
    assert_eq!(asked.len(), 2, "one plan and one correction");
    assert!(asked[1].contains("Failed command (exit status 2)"));
    assert!(asked[1].contains("broken pipe dream") && asked[1].contains("do it"));

    // Nobody to ask and no `--yes`: the plan is shown and not run.
    let unasked = run(against(&sandbox, &server, &["run", "be", "quiet"])).await;
    assert_eq!(unasked.code, Some(1), "{}", unasked.stderr);
    assert_eq!(unasked.stdout, "");
    assert!(unasked.stderr.contains("$ true"), "{}", unasked.stderr);
    assert!(
        unasked
            .stderr
            .contains("Run it?  no (no terminal to ask on)"),
        "{}",
        unasked.stderr
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn fix_repairs_what_the_shell_integration_hands_over() {
    let server = provider(&[&proposing("echo repaired"), &proposing("echo again")]).await;
    let sandbox = Sandbox::new();

    let mut handed = against(&sandbox, &server, &["fix", "--yes"]);
    handed
        .env("GPTERMINAL_LAST_COMMAND", "ehco repaired")
        .env("GPTERMINAL_LAST_STATUS", "127");
    let repaired = run(handed).await;
    assert_eq!(repaired.code, Some(0), "{}", repaired.stderr);
    assert_eq!(repaired.stdout, "repaired\n");
    assert!(repaired.stderr.contains("- last command, exit status 127"));
    assert!(repaired.stderr.contains("$ ehco repaired"));
    let asked = questions(&server).await;
    assert!(asked[0].contains("Failed command (exit status 127)"));
    assert!(asked[0].contains("ehco repaired"));
    assert!(
        !asked[0].contains("What it printed"),
        "it was not run again"
    );

    let mut succeeded = against(&sandbox, &server, &["fuck"]);
    succeeded
        .env("GPTERMINAL_LAST_COMMAND", "ls")
        .env("GPTERMINAL_LAST_STATUS", "0");
    let nothing = run(succeeded).await;
    assert_eq!(nothing.code, Some(0));
    assert!(nothing.stderr.contains("the last command succeeded"));
    assert_eq!(questions(&server).await.len(), 1, "the model was not asked");

    // `--rerun` for a command the policy wants confirmed, with nobody
    // asked: it is not run again, and `fix` says so.
    let mut unconfirmed = against(&sandbox, &server, &["fix", "--rerun", "--yes"]);
    unconfirmed
        .env("GPTERMINAL_LAST_COMMAND", "sudo -n false")
        .env("GPTERMINAL_LAST_STATUS", "1");
    let skipped = run(unconfirmed).await;
    assert_eq!(skipped.code, Some(0), "{}", skipped.stderr);
    assert_eq!(skipped.stdout, "again\n");
    assert!(
        skipped.stderr.contains(
            "! not run again: it needs confirmation, and `--yes` answers only for the repair"
        ),
        "{}",
        skipped.stderr
    );
    assert!(!questions(&server).await[1].contains("What it printed"));

    // No integration: the history file of the shell, and `fix` says so.
    let history = sandbox.config_dir().with_file_name("history");
    std::fs::write(&history, "ls\nmkae build\ngptdo something\n").unwrap();
    let mut unaided = against(&sandbox, &server, &["fix", "--yes"]);
    unaided
        .env("GPTERMINAL_SHELL", "bash")
        .env("HISTFILE", &history)
        .env_remove("HISTTIMEFORMAT");
    let from_history = run(unaided).await;
    assert!(
        from_history.stderr.contains(&format!(
            "- last command taken from {} (exit status not known)",
            history.display()
        )),
        "{}",
        from_history.stderr
    );
    assert!(from_history.stderr.contains("$ mkae build"));
}

#[tokio::test(flavor = "multi_thread")]
async fn risk_gives_the_local_verdict_with_and_without_a_provider() {
    let server = provider(&[
        r#"{"score": 9, "level": "danger", "summary": "erases the disk", "risks": ["everything is lost"]}"#,
    ])
    .await;
    let sandbox = Sandbox::new();

    // Everything after the command's first word is the command.
    let assessed = run(against(
        &sandbox,
        &server,
        &["risk", "--json", "rm", "-rf", "/"],
    ))
    .await;
    assert_eq!(assessed.code, Some(0), "{}", assessed.stderr);
    let document: Value = serde_json::from_str(&assessed.stdout).expect("one JSON document");
    assert_eq!(document["command"], "rm -rf /");
    assert_eq!(document["policy"]["decision"], "denied");
    assert!(!document["policy"]["reasons"].as_array().unwrap().is_empty());
    assert_eq!(
        document["risk"],
        json!({"score": 9, "level": "danger", "summary": "erases the disk", "risks": ["everything is lost"]})
    );

    // Without a credential the verdict still comes, piped in this time.
    let mut offline = sandbox.run(&["risk"]);
    offline.write_stdin("sudo reboot\n");
    let offline = run(offline).await;
    assert_eq!(offline.code, Some(1));
    assert!(
        offline
            .stdout
            .starts_with("Evaluating risk of: sudo reboot\nPolicy: "),
        "{}",
        offline.stdout
    );
    assert!(offline.stderr.starts_with("Error: "), "{}", offline.stderr);
    assert!(offline.stderr.contains("\n  hint: "), "{}", offline.stderr);

    let nothing = run(sandbox.run(&["risk"])).await;
    assert_eq!(nothing.code, Some(2), "{}", nothing.stderr);
}

/// On a config file that does not parse, one that names an
/// unknown provider and a variable with an invalid value, `risk` still
/// gives the local verdict and `gptdo --json` still prints its report. Each
/// says what is wrong, and nothing is sent to the provider the settings
/// would otherwise reach.
#[tokio::test(flavor = "multi_thread")]
async fn risk_and_gptdo_json_run_on_settings_that_cannot_be_used() {
    let server = provider(&[]).await;
    let cases = [
        ("model: [unclosed\n", None, "is not a valid settings file"),
        ("provider: claude\n", None, "provider must be one of"),
        (
            "",
            Some(("GPTERMINAL_PROVIDER", "bogus")),
            "GPTERMINAL_PROVIDER: provider must be one of",
        ),
    ];
    for (file, variable, problem) in cases {
        let sandbox = Sandbox::new();
        sandbox.write_config(file);
        let with = |args: &[&str]| {
            let mut command = against(&sandbox, &server, args);
            if let Some((name, value)) = variable {
                command.env(name, value);
            }
            command
        };

        let verdict = run(with(&["risk", "rm", "-rf", "/"])).await;
        assert_eq!(verdict.code, Some(1), "{}", verdict.stderr);
        assert!(
            verdict
                .stdout
                .starts_with("Evaluating risk of: rm -rf /\nPolicy: denied ("),
            "{}",
            verdict.stdout
        );
        assert!(
            verdict
                .stderr
                .starts_with("Error: the model's assessment could not be made\n"),
            "{}",
            verdict.stderr
        );
        assert!(verdict.stderr.contains(problem), "{}", verdict.stderr);

        let document = run(with(&["risk", "--json", "rm", "-rf", "/"])).await;
        assert_eq!(document.code, Some(1), "{}", document.stderr);
        let document: Value = serde_json::from_str(&document.stdout).expect("one JSON document");
        assert_eq!(document["policy"]["decision"], "denied");
        assert!(document.get("risk").is_none(), "{document}");
        assert!(
            document["error"]
                .as_str()
                .is_some_and(|e| e.contains(problem)),
            "{document}"
        );

        let report = run(with(&["gptdo", "--json", "look", "around"])).await;
        assert_eq!(report.code, Some(1), "{}", report.stderr);
        let report: Value = serde_json::from_str(&report.stdout).expect("one JSON document");
        assert_eq!(report["aborted"], true);
        assert!(
            report["error"]
                .as_str()
                .is_some_and(|e| e.contains(problem)),
            "{report}"
        );

        // Without `--json` there is no report to give, and no run.
        let refused = run(with(&["gptdo", "look", "around"])).await;
        assert_eq!(refused.code, Some(1));
        assert_eq!(refused.stdout, "");
        assert!(refused.stderr.contains(problem), "{}", refused.stderr);
    }
    assert!(questions(&server).await.is_empty(), "nothing was sent");
}

#[tokio::test(flavor = "multi_thread")]
async fn gptdo_reports_a_run_as_one_json_document() {
    let sandbox = Sandbox::new();
    let step_one = json!({
        "message": "look around",
        "done": false,
        "commands": ["echo visible", "sudo true", "echo never"],
        "rollback": ["", "", ""],
    })
    .to_string();
    let done =
        json!({"message": "", "done": true, "commands": [], "summary": "looked"}).to_string();
    let server = provider(&[&step_one, &done]).await;

    let reported = run(against(
        &sandbox,
        &server,
        &["gptdo", "--json", "--session", "look", "look", "around"],
    ))
    .await;
    assert_eq!(reported.code, Some(0), "{}", reported.stderr);
    let document: Value = serde_json::from_str(&reported.stdout).expect("one JSON document");
    assert_eq!(document["schema_version"], 1);
    assert_eq!(document["request"], "look around");
    assert_eq!(document["completed"], true);
    assert_eq!(document["aborted"], false);
    assert_eq!(document["summary"], "looked");
    let commands = document["steps"][0]["commands"].as_array().unwrap();
    assert_eq!(commands.len(), 2);
    assert_eq!(
        commands[0],
        json!({"command": "echo visible", "decision": "allowed", "ran": true, "exit_code": 0, "output": "visible\n"})
    );
    assert_eq!(commands[1]["decision"], "needs_confirm");
    assert_eq!(commands[1]["ran"], false);
    // What a person would read goes to standard error, the command's
    // output included.
    assert!(reported.stderr.contains("Step 1"), "{}", reported.stderr);
    assert!(reported.stderr.contains("visible\n"), "{}", reported.stderr);

    let session: Value = serde_json::from_str(
        &std::fs::read_to_string(sandbox.config_dir().join("sessions").join("look.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(session["kind"], "gptdo");
    assert_eq!(session["gptdo"]["completed"], true);
    assert_eq!(session["gptdo"]["auto_approve"], false);
    assert_eq!(
        session["gptdo"]["messages"][1],
        json!({"role": "user", "content": "look around"})
    );

    // The same name again: the finished run gives way to the new one. The
    // script is spent, so this run is aborted, and the report says so with
    // a failing status.
    let aborted = run(against(
        &sandbox,
        &server,
        &["gptdo", "--json", "--session", "look", "more"],
    ))
    .await;
    assert_eq!(aborted.code, Some(1));
    let document: Value = serde_json::from_str(&aborted.stdout).expect("one JSON document");
    assert_eq!(document["steps"], Value::Null);
    assert_eq!(document["aborted"], true);
    assert!(
        document["error"]
            .as_str()
            .unwrap()
            .contains("no further reply")
    );
    assert!(aborted.stderr.contains("Error: "), "{}", aborted.stderr);
    let replaced: Value = serde_json::from_str(
        &std::fs::read_to_string(sandbox.config_dir().join("sessions").join("look.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(replaced["gptdo"]["request"], "more");
    assert_eq!(replaced["gptdo"]["completed"], false);

    // That run is not finished: a third one under the name is refused, and
    // told how to go on.
    let refused = run(against(
        &sandbox,
        &server,
        &["gptdo", "--yes", "--session", "look", "again"],
    ))
    .await;
    assert_eq!(refused.code, Some(1));
    assert!(
        refused
            .stderr
            .contains("Error: session \"look\" holds a run that is not finished"),
        "{}",
        refused.stderr
    );
    assert!(
        refused.stderr.contains("`gpterminal resume look`"),
        "{}",
        refused.stderr
    );

    // No credential at all still yields a document.
    let unconfigured = run(sandbox.run(&["gptdo", "--json", "anything"])).await;
    assert_eq!(unconfigured.code, Some(1));
    let document: Value = serde_json::from_str(&unconfigured.stdout).expect("one JSON document");
    assert_eq!(document["aborted"], true);
    assert_eq!(document["completed"], false);

    // Without `--json` or `--yes` somebody has to be there to ask.
    let unattended = run(against(&sandbox, &server, &["gptdo", "anything"])).await;
    assert_eq!(unattended.code, Some(1));
    assert!(
        unattended
            .stderr
            .contains("there is no terminal to approve commands on"),
        "{}",
        unattended.stderr
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn gptdo_reports_a_command_it_was_stopped_in_as_one_that_ran() {
    let waiting = json!({
        "message": "wait",
        "done": false,
        "commands": ["echo started; sleep 30"],
    })
    .to_string();
    let server = provider(&[&waiting]).await;
    let sandbox = Sandbox::new();
    let mut child = started(
        &sandbox,
        &server,
        &["gptdo", "--json", "--yes", "wait", "a", "while"],
    );

    // A `--json` run shows what a command prints on standard error as it
    // arrives: once `started` is there, the command is running.
    let mut stderr = BufReader::new(child.stderr.take().expect("stderr is piped"));
    let mut seen = String::new();
    loop {
        let mut line = String::new();
        let read = stderr.read_line(&mut line).await.expect("read stderr");
        assert!(read > 0, "the run ended before its command printed: {seen}");
        if line == "started\n" {
            break;
        }
        seen.push_str(&line);
    }
    let pid = child.id().expect("the process is running").to_string();
    let sent = Program::new("kill")
        .args(["-INT", &pid])
        .output()
        .await
        .expect("send the signal");
    assert!(sent.success(), "kill failed: {}", sent.stderr_text());

    let (code, stdout) = ended(child).await;
    assert_eq!(code, Some(130));
    let document: Value = serde_json::from_str(&stdout).expect("one JSON document");
    assert_eq!(document["completed"], false);
    assert_eq!(document["aborted"], true);
    assert_eq!(document["error"], "interrupted");
    // It printed, and may have done more: a reader must not take it for a
    // command that never ran.
    assert_eq!(
        document["steps"][0]["commands"][0],
        json!({
            "command": "echo started; sleep 30",
            "decision": "allowed",
            "ran": true,
            "exit_code": 130,
            "output": "started\n",
            "error": "interrupted",
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn gptdo_prints_its_report_from_a_working_directory_that_is_gone() {
    let sandbox = Sandbox::new();
    let gone = sandbox.config_dir().with_file_name("gone");
    std::fs::create_dir(&gone).expect("a directory to lose");
    // The shell removes the directory it stands in, then becomes the binary.
    let (set, removed) = sandbox.environment();
    let mut program = Program::new("/bin/sh")
        .args([
            "-c",
            "rmdir ../gone && exec \"$0\" gptdo --json --yes anything",
            env!("CARGO_BIN_EXE_gpterminal"),
        ])
        .current_dir(&gone);
    for name in removed {
        program = program.env_remove(name);
    }
    let finished = program.envs(set).output().await.expect("run the shell");

    assert_eq!(finished.code, Some(1), "{}", finished.stderr_text());
    let document: Value = serde_json::from_str(&finished.stdout_text()).expect("one JSON document");
    assert_eq!(
        document,
        json!({
            "schema_version": 1,
            "request": "anything",
            "cwd": "",
            "steps": null,
            "completed": false,
            "aborted": true,
            "error": "cannot tell the working directory",
        })
    );
    let stderr = finished.stderr_text();
    assert!(
        stderr.starts_with("Error: cannot tell the working directory\n"),
        "{stderr}"
    );
    assert!(
        stderr.contains("hint: change to a directory that exists and start the run again"),
        "{stderr}"
    );
}
