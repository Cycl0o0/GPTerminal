//! `run_command`, `execute_code` and the hooks, with a POSIX shell: the
//! lines these tests run are written for one.

use std::fs;
use std::time::Duration;

use gpterminal_core::env::MapEnv;
use gpterminal_core::settings::ApprovalMode;
use gpterminal_exec::Decision;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::services::FakeMcp;
use super::{Fixture, Recorder, lock, shown};
use crate::approval::{AlwaysScope, Approval, ApprovalRequest};
use crate::toolbox::ToolStatus;
use crate::tools::Tools;

fn command(line: &str) -> serde_json::Value {
    json!({ "command": line })
}

#[tokio::test]
async fn a_command_that_only_inspects_runs_in_every_mode_without_asking() {
    let fixture = Fixture::new();
    fixture.write("notes.txt", "hello\n");
    for &mode in ApprovalMode::ALL {
        let outcome = fixture
            .call(mode, "run_command", command(" cat notes.txt "))
            .await;
        assert_eq!(outcome.status, ToolStatus::Ok, "{mode:?}");
        assert_eq!(
            outcome.text,
            "Command: cat notes.txt\nExit code: 0\nOutput:\nhello"
        );
        assert_eq!(outcome.exit_code, Some(0));
    }
    assert!(fixture.requests().is_empty());
}

#[tokio::test]
async fn a_command_is_a_shell_line_with_pipes_and_patterns() {
    let fixture = Fixture::new();
    for file in ["a.go", "b.go", "c.txt"] {
        fixture.write(file, "");
    }
    let outcome = fixture
        .call(
            ApprovalMode::Default,
            "run_command",
            command("ls *.go | wc -l"),
        )
        .await;
    assert_eq!(outcome.text.lines().last().unwrap().trim(), "2");
    // 3.x refused these as paths outside the workspace before anyone could
    // approve them.
    let slashes = fixture
        .call(
            ApprovalMode::Default,
            "run_command",
            command("grep -c '/api/v1' c.txt"),
        )
        .await;
    assert_eq!(
        (slashes.status, slashes.exit_code),
        (ToolStatus::Ok, Some(1)),
        "{}",
        slashes.text
    );
    assert!(fixture.requests().is_empty());
}

#[tokio::test]
async fn a_command_that_changes_things_is_refused_in_plan_asked_about_and_run_in_yolo() {
    let fixture = Fixture::new();
    let line = command("touch made.txt");

    let planned = fixture
        .call(ApprovalMode::Plan, "run_command", line.clone())
        .await;
    assert_eq!(planned.status, ToolStatus::Denied);
    assert_eq!(
        planned.text,
        "Command not run: plan mode is read-only. Describe it in your plan; it will run after \
         the plan is approved."
    );
    for mode in [ApprovalMode::Default, ApprovalMode::AutoEdit] {
        let refused = fixture.call(mode, "run_command", line.clone()).await;
        assert_eq!(
            (refused.status, refused.text.as_str()),
            (ToolStatus::Denied, "Command rejected by user."),
            "{mode:?}"
        );
    }
    assert!(!fixture.path("made.txt").exists());

    let requests = fixture.requests();
    assert_eq!(requests.len(), 2);
    let ApprovalRequest::Command(request) = &requests[0] else {
        panic!("{:?}", requests[0]);
    };
    assert_eq!(request.verdict.command(), "touch made.txt");
    assert_eq!(request.verdict.decision(), Decision::Allowed);
    assert_eq!(request.cwd, fixture.root());
    assert_eq!(requests[0].always(), Some(AlwaysScope::AllowedCommands));

    fixture.answer([Approval::Yes]);
    let approved = fixture
        .call(ApprovalMode::Default, "run_command", line)
        .await;
    assert_eq!(approved.status, ToolStatus::Ok, "{}", approved.text);
    assert!(fixture.path("made.txt").exists());

    let unasked = fixture
        .call(ApprovalMode::Yolo, "run_command", command("touch yolo.txt"))
        .await;
    assert_eq!(unasked.status, ToolStatus::Ok);
    assert!(fixture.path("yolo.txt").exists());
    assert_eq!(fixture.requests().len(), 3);
}

#[tokio::test]
async fn a_command_the_policy_denies_runs_in_no_mode_and_nobody_is_asked() {
    for env in [
        MapEnv::new(),
        MapEnv::new().with("GPTERMINAL_EXEC_POLICY", "0"),
    ] {
        let fixture = Fixture::configured("", env, |tools| tools);
        fixture.answer([Approval::Always, Approval::Yes]);
        for &mode in ApprovalMode::ALL {
            let outcome = fixture
                .call(mode, "run_command", command("rm -rf / --no-preserve-root"))
                .await;
            assert_eq!(outcome.status, ToolStatus::Denied, "{mode:?}");
            assert!(
                outcome
                    .text
                    .starts_with("Error: command denied by local policy: "),
                "{}",
                outcome.text
            );
            assert_eq!(outcome.exit_code, None);
        }
        assert!(fixture.requests().is_empty());
    }
}

#[tokio::test]
async fn always_covers_allowed_commands_and_never_one_that_needs_confirmation() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.path("build")).unwrap();
    fixture.answer([Approval::Always]);
    for file in ["a", "b"] {
        let outcome = fixture
            .call(
                ApprovalMode::Default,
                "run_command",
                command(&format!("touch {file}")),
            )
            .await;
        assert_eq!(outcome.status, ToolStatus::Ok);
    }
    assert_eq!(fixture.requests().len(), 1);

    // An answer of always to a line that needs confirmation is a yes for
    // that line and nothing more.
    fixture.answer([Approval::Always]);
    let risky = command("rm -rf build");
    let confirmed = fixture
        .call(ApprovalMode::Default, "run_command", risky.clone())
        .await;
    assert_eq!(confirmed.status, ToolStatus::Ok, "{}", confirmed.text);
    assert!(!fixture.path("build").exists());
    let again = fixture
        .call(ApprovalMode::Default, "run_command", risky)
        .await;
    assert_eq!(again.text, "Command rejected by user.");

    let requests = fixture.requests();
    assert_eq!(requests.len(), 3);
    let ApprovalRequest::Command(request) = &requests[1] else {
        panic!("{:?}", requests[1]);
    };
    assert_eq!(request.verdict.decision(), Decision::NeedsConfirm);
    assert!(!request.verdict.reasons().is_empty());
    assert_eq!(requests[1].always(), None);
}

#[tokio::test]
async fn the_approval_names_paths_outside_the_workspace_and_not_those_inside() {
    let fixture = Fixture::new();
    fixture.write("sub/keep.txt", "");
    let inside = fixture.path("sub/keep.txt");
    let line = format!(
        "cp {} /tmp/gpterminal-test-copy && cp sub/keep.txt ../sibling",
        shown(&inside)
    );
    fixture
        .call(ApprovalMode::Default, "run_command", command(&line))
        .await;
    let requests = fixture.requests();
    let ApprovalRequest::Command(request) = &requests[0] else {
        panic!("{:?}", requests[0]);
    };
    assert_eq!(
        request.outside_paths,
        ["/tmp/gpterminal-test-copy", "../sibling"]
    );
}

#[tokio::test]
async fn output_arrives_while_the_command_runs_and_the_exit_status_is_reported() {
    let fixture = Fixture::new();
    let progress = Recorder::default();
    let outcome = fixture
        .call_with(
            ApprovalMode::Yolo,
            "run_command",
            command("echo out; echo err >&2; exit 3"),
            &progress,
            &CancellationToken::new(),
        )
        .await;
    assert_eq!(outcome.status, ToolStatus::Ok);
    assert_eq!(outcome.exit_code, Some(3));
    assert!(
        outcome
            .text
            .starts_with("Command: echo out; echo err >&2; exit 3\nExit code: 3\nOutput:\n"),
        "{}",
        outcome.text
    );
    let live = lock(&progress.output).clone();
    assert!(live.contains("out\n") && live.contains("err\n"), "{live:?}");

    let silent = fixture
        .call(ApprovalMode::Yolo, "run_command", command("true"))
        .await;
    assert_eq!(
        silent.text,
        "Command: true\nExit code: 0\nOutput:\n(no output)"
    );
    assert_eq!(
        fixture.error("run_command", command("   ")).await,
        "command cannot be empty"
    );
}

#[tokio::test]
async fn every_byte_a_command_prints_reaches_the_live_view() {
    let fixture = Fixture::new();
    let progress = Recorder::default();
    let outcome = fixture
        .call_with(
            ApprovalMode::Yolo,
            "run_command",
            command("head -c 3000000 /dev/zero | tr '\\0' x"),
            &progress,
            &CancellationToken::new(),
        )
        .await;
    assert_eq!(outcome.exit_code, Some(0), "{}", outcome.text);
    let live = lock(&progress.output);
    assert_eq!(live.len(), 3_000_000);
    assert!(live.bytes().all(|byte| byte == b'x'));
}

#[tokio::test]
async fn long_output_keeps_its_head_and_its_tail() {
    let fixture = Fixture::new();
    let outcome = fixture
        .call(
            ApprovalMode::Yolo,
            "run_command",
            command("echo FIRST; i=0; while [ $i -lt 9000 ]; do echo 0123456789; i=$((i+1)); done; echo LAST"),
        )
        .await;
    assert!(
        outcome.text.contains("Output:\nFIRST\n"),
        "{}",
        &outcome.text[..200]
    );
    assert!(outcome.text.ends_with("\nLAST"));
    assert!(outcome.text.contains(" characters omitted ...]"));
    assert!(outcome.text.chars().count() < 60_200);
}

#[tokio::test]
async fn a_command_that_runs_too_long_is_stopped_and_says_so() {
    let fixture = Fixture::configured("command_timeout: 1\n", MapEnv::new(), |tools| tools);
    let outcome = fixture
        .call(
            ApprovalMode::Yolo,
            "run_command",
            command("echo waiting; sleep 30"),
        )
        .await;
    assert_eq!(outcome.status, ToolStatus::Ok);
    assert_eq!(outcome.exit_code, Some(124));
    assert_eq!(
        outcome.text,
        "Command: echo waiting; sleep 30\nExit code: 124\nOutput:\nwaiting\n[stopped: the \
         command ran longer than 1 seconds]"
    );
    assert!(outcome.duration < Duration::from_secs(20));
}

#[tokio::test]
async fn cancelling_stops_a_running_command_and_keeps_what_it_printed() {
    let fixture = Fixture::new();
    let cancel = CancellationToken::new();
    let progress = Recorder {
        cancel_on_output: Some(cancel.clone()),
        ..Recorder::default()
    };
    let outcome = fixture
        .call_with(
            ApprovalMode::Yolo,
            "run_command",
            command("echo started; sleep 30; echo finished"),
            &progress,
            &cancel,
        )
        .await;
    assert_eq!(outcome.status, ToolStatus::Cancelled);
    assert_eq!(
        outcome.text,
        "Command: echo started; sleep 30; echo finished\nCancelled before it finished.\n\
         Output:\nstarted"
    );
    assert!(outcome.duration < Duration::from_secs(20));
}

#[tokio::test]
async fn a_line_that_is_only_a_cd_moves_the_working_directory_of_every_tool() {
    let fixture = Fixture::new();
    fixture.write("sub/inner.txt", "inner\n");
    let moved = fixture
        .call(ApprovalMode::Plan, "run_command", command("cd sub"))
        .await;
    assert_eq!(
        moved.text,
        format!(
            "Command: cd sub\nExit code: 0\nOutput:\nWorking directory is now {}",
            shown(&fixture.path("sub"))
        )
    );
    let listed = fixture
        .call(ApprovalMode::Plan, "run_command", command("ls"))
        .await;
    assert!(
        listed.text.ends_with("Output:\ninner.txt"),
        "{}",
        listed.text
    );
    assert!(
        fixture
            .ok("read_file", json!({"path": "inner.txt"}))
            .await
            .ends_with("\n\ninner\n")
    );
    assert_eq!(
        fixture.ok("glob", json!({"pattern": "*.txt"})).await,
        "inner.txt"
    );

    let back = fixture
        .call(ApprovalMode::Plan, "run_command", command("cd -"))
        .await;
    assert!(
        back.text
            .ends_with(&format!("now {}", shown(&fixture.root()))),
        "{}",
        back.text
    );
    let missing = fixture
        .call(ApprovalMode::Plan, "run_command", command("cd nowhere"))
        .await;
    assert_eq!(missing.exit_code, Some(1));
    assert!(
        missing
            .text
            .starts_with("Command: cd nowhere\nExit code: 1\nOutput:\ncd: ")
    );

    // A cd that is part of a longer line is that line's own business.
    fixture
        .call(ApprovalMode::Plan, "run_command", command("cd sub && ls"))
        .await;
    assert_eq!(fixture.tools.cwd(), fixture.root());
}

#[tokio::test]
async fn outside_the_workspace_commands_run_but_file_tools_still_refuse() {
    let fixture = Fixture::new();
    let elsewhere = tempfile::tempdir().unwrap();
    fs::write(elsewhere.path().join("other.txt"), "other").unwrap();
    let moved = fixture
        .call(
            ApprovalMode::Default,
            "run_command",
            command(&format!("cd {}", shown(elsewhere.path()))),
        )
        .await;
    assert!(
        moved
            .text
            .contains("(outside the workspace: file tools still reach only "),
        "{}",
        moved.text
    );
    let listed = fixture
        .call(ApprovalMode::Default, "run_command", command("ls"))
        .await;
    assert!(listed.text.ends_with("other.txt"), "{}", listed.text);
    assert!(
        fixture
            .error("read_file", json!({"path": "other.txt"}))
            .await
            .contains("is outside the workspace")
    );
}

#[tokio::test]
async fn a_read_only_session_runs_inspection_and_nothing_else() {
    let fixture = Fixture::configured("", MapEnv::new(), Tools::read_only);
    fixture.write("a.txt", "text\n");
    let read = fixture
        .call(ApprovalMode::Yolo, "run_command", command("cat a.txt"))
        .await;
    assert_eq!(read.status, ToolStatus::Ok);
    for line in ["touch b.txt", "find . -name a.txt -delete", "rm -rf build"] {
        let outcome = fixture
            .call(ApprovalMode::Yolo, "run_command", command(line))
            .await;
        assert_eq!(outcome.status, ToolStatus::Denied, "{line}");
        assert_eq!(
            outcome.text,
            "Error: this command is not allowed in read-only chat mode: only commands that \
             inspect state can run here"
        );
    }
    assert!(fixture.path("a.txt").exists() && !fixture.path("b.txt").exists());
    assert!(fixture.requests().is_empty());
}

#[tokio::test]
async fn what_3x_let_through_as_safe_is_now_asked_about_or_refused_in_plan_mode() {
    let fixture = Fixture::new();
    fixture.write("victim.txt", "");
    for line in [
        "find . -name victim.txt -delete",
        "find . -name victim.txt -exec rm {} +",
        "git diff --output=../../x",
    ] {
        let planned = fixture
            .call(ApprovalMode::Plan, "run_command", command(line))
            .await;
        assert_eq!(planned.status, ToolStatus::Denied, "{line}");
        let asked = fixture
            .call(ApprovalMode::Default, "run_command", command(line))
            .await;
        assert_eq!(asked.text, "Command rejected by user.", "{line}");
    }
    assert!(fixture.path("victim.txt").exists());
    assert_eq!(fixture.requests().len(), 3);
}

fn hooks_config(log: &std::path::Path) -> String {
    let log = shown(log);
    format!(
        "hooks:\n  pre_tool:\n    - command: echo \"pre_tool $GPT_TOOL\" >> {log}\n  \
         post_tool:\n    - command: echo \"post_tool $GPT_TOOL $GPT_EXIT_CODE\" >> {log}\n    \
         - command: cat >> {log}; exit 7\n  pre_command:\n    - command: echo \"pre_command \
         $GPT_COMMAND\" >> {log}\n  post_command:\n    - command: echo \"post_command \
         $GPT_EXIT_CODE\" >> {log}\n"
    )
}

#[tokio::test]
async fn the_users_hooks_fire_around_tools_and_commands_and_a_failing_one_is_a_notice() {
    let log_dir = tempfile::tempdir().unwrap();
    let log = log_dir.path().join("hooks.log");
    let fixture = Fixture::configured(&hooks_config(&log), MapEnv::new(), |tools| tools);
    fixture.write("a.txt", "content\n");

    let progress = Recorder::default();
    let outcome = fixture
        .call_with(
            ApprovalMode::Yolo,
            "run_command",
            command("echo ran; exit 2"),
            &progress,
            &CancellationToken::new(),
        )
        .await;
    assert_eq!(outcome.exit_code, Some(2));
    assert_eq!(
        fs::read_to_string(&log).unwrap(),
        "pre_tool run_command\npre_command echo ran; exit 2\npost_command 2\npost_tool \
         run_command 2\nCommand: echo ran; exit 2\nExit code: 2\nOutput:\nran"
    );
    // The hook that failed is reported; the call's result stands.
    assert_eq!(
        *lock(&progress.notices),
        ["hook post_tool #2 exited with status 7"]
    );

    fs::remove_file(&log).unwrap();
    fixture.ok("list_directory", json!({})).await;
    let logged = fs::read_to_string(&log).unwrap();
    assert!(
        logged.starts_with("pre_tool list_directory\npost_tool list_directory 0\nDirectory: "),
        "{logged}"
    );
    assert!(!logged.contains("pre_command"));

    fs::remove_file(&log).unwrap();
    fixture.error("read_file", json!({"path": "missing"})).await;
    assert!(
        fs::read_to_string(&log)
            .unwrap()
            .contains("post_tool read_file 1\nError: open file"),
    );
}

#[tokio::test]
async fn a_call_cancelled_while_its_pre_tool_hook_runs_does_nothing() {
    let mcp = FakeMcp::offering(vec![FakeMcp::tool("close_issue", false)]);
    let fixture = Fixture::configured(
        "hooks:\n  pre_tool:\n    - command: exit 3\n",
        MapEnv::new(),
        {
            let mcp = mcp.clone();
            |tools| tools.with_mcp(mcp)
        },
    );
    for (tool, arguments) in [
        ("write_file", json!({"path": "a.txt", "content": "x"})),
        ("save_memory", json!({"key": "k", "value": "v"})),
        ("close_issue", json!({"id": 7})),
    ] {
        // The hook's failure is reported while the call is still before
        // its action, and that is when the turn is cancelled.
        let cancel = CancellationToken::new();
        let progress = Recorder {
            cancel_on_notice: Some(cancel.clone()),
            ..Recorder::default()
        };
        let outcome = fixture
            .call_with(ApprovalMode::Yolo, tool, arguments, &progress, &cancel)
            .await;
        assert_eq!(
            *lock(&progress.notices),
            ["hook pre_tool #1 exited with status 3"]
        );
        assert_eq!(outcome.status, ToolStatus::Cancelled, "{tool}");
    }
    assert!(!fixture.path("a.txt").exists());
    assert!(!fixture.state.path().join("memory.json").exists());
    assert!(lock(&mcp.calls).is_empty());
}

#[tokio::test]
async fn code_is_shown_to_the_user_and_runs_only_on_yes() {
    let fixture = Fixture::new();
    let arguments = json!({"language": "sh", "code": "echo from the script\nexit 4\n"});

    let planned = fixture
        .call(ApprovalMode::Plan, "execute_code", arguments.clone())
        .await;
    assert_eq!(planned.status, ToolStatus::Denied);
    assert_eq!(
        planned.text,
        "Code not executed: plan mode is read-only. It will run after the plan is approved."
    );
    for mode in [ApprovalMode::Default, ApprovalMode::AutoEdit] {
        let refused = fixture.call(mode, "execute_code", arguments.clone()).await;
        assert_eq!(
            (refused.status, refused.text.as_str()),
            (ToolStatus::Denied, "Code execution rejected by user.")
        );
    }
    let requests = fixture.requests();
    assert_eq!(requests.len(), 2);
    let ApprovalRequest::Code(request) = &requests[0] else {
        panic!("{:?}", requests[0]);
    };
    assert_eq!(request.language, "bash");
    assert_eq!(request.source, "echo from the script\nexit 4\n");
    assert!(request.program.is_absolute());
    assert_eq!(
        request.policy.as_ref().unwrap().command(),
        "echo from the script\nexit 4\n"
    );
    assert_eq!(requests[0].always(), None);

    fixture.answer([Approval::Yes]);
    let progress = Recorder::default();
    let ran = fixture
        .call_with(
            ApprovalMode::Default,
            "execute_code",
            arguments,
            &progress,
            &CancellationToken::new(),
        )
        .await;
    assert_eq!(ran.status, ToolStatus::Ok, "{}", ran.text);
    // Headed by the name the model used, as in 3.x; the request names the
    // language.
    assert_eq!(ran.text, "[sh]\nExit code: 4\nOutput:\nfrom the script");
    assert_eq!(ran.exit_code, Some(4));
    assert_eq!(*lock(&progress.output), "from the script\n");
}

#[tokio::test]
async fn code_runs_unasked_in_yolo_from_the_working_directory() {
    let fixture = Fixture::new();
    fixture.write("data.txt", "42\n");
    let outcome = fixture
        .call(
            ApprovalMode::Yolo,
            "execute_code",
            json!({"language": "bash", "code": "cat data.txt"}),
        )
        .await;
    assert_eq!(outcome.text, "[bash]\nExit code: 0\nOutput:\n42");
    assert!(fixture.requests().is_empty());
}

#[tokio::test]
async fn a_script_the_policy_denies_as_a_command_is_denied_as_code() {
    let fixture = Fixture::new();
    fixture.answer([Approval::Yes]);
    for &mode in ApprovalMode::ALL {
        if mode == ApprovalMode::Plan {
            continue;
        }
        let outcome = fixture
            .call(
                mode,
                "execute_code",
                json!({"language": "bash", "code": "echo cleaning\nrm -rf / --no-preserve-root\n"}),
            )
            .await;
        assert_eq!(outcome.status, ToolStatus::Denied, "{mode:?}");
        assert!(
            outcome
                .text
                .starts_with("Error: command denied by local policy: "),
            "{}",
            outcome.text
        );
    }
    assert!(fixture.requests().is_empty());
}

#[tokio::test]
async fn a_named_pipe_is_not_opened_as_a_file() {
    let fixture = Fixture::new();
    let made = fixture
        .call(ApprovalMode::Yolo, "run_command", command("mkfifo pipe"))
        .await;
    assert_eq!(made.exit_code, Some(0), "{}", made.text);
    // Opening it would wait for a writer that never comes.
    assert!(
        fixture
            .error("read_file", json!({"path": "pipe"}))
            .await
            .ends_with("is not a regular file")
    );
    let written = fixture
        .call(
            ApprovalMode::Yolo,
            "write_file",
            json!({"path": "pipe", "content": "x"}),
        )
        .await;
    assert_eq!(written.status, ToolStatus::Error);
    assert!(
        written.text.ends_with("is not a regular file"),
        "{}",
        written.text
    );
}

#[tokio::test]
async fn code_in_a_language_that_cannot_run_is_an_error() {
    let fixture = Fixture::new();
    assert!(
        fixture
            .error("execute_code", json!({"language": "cobol", "code": "x"}))
            .await
            .starts_with("unsupported language \"cobol\"; supported: ")
    );
    assert_eq!(
        fixture
            .error("execute_code", json!({"language": "bash", "code": " \n"}))
            .await,
        "code cannot be empty"
    );
    let read_only = Fixture::configured("", MapEnv::new(), Tools::read_only);
    let outcome = read_only
        .call(
            ApprovalMode::Yolo,
            "execute_code",
            json!({"language": "bash", "code": "echo hi"}),
        )
        .await;
    assert_eq!(
        outcome.text,
        "Error: execute_code is not available in read-only chat mode"
    );
}
