use gpterminal_exec::Decision;
use serde_json::json;

use super::report::{CommandReport, RunReport, StepReport};
use super::step;

// These run their commands through `sh`: see `run/tests.rs`.
#[cfg(unix)]
mod workflow;

#[test]
fn a_step_is_read_from_a_fenced_reply_with_prose_and_braces_after_it() {
    let reply = "```json\n{\"Message\": \" go \", \"done\": false, \"commands\": [\" ls \", \"  \", \"pwd\"], \
                 \"rollback\": [\"\", \"x\", \" cd - \"]}\n```\nThat is {all}.";
    let (read, kept) = step::read(reply).expect("a step");
    assert_eq!(read.message, "go");
    assert!(!read.done);
    let commands: Vec<(&str, &str)> = read
        .commands
        .iter()
        .map(|proposed| (proposed.command.as_str(), proposed.rollback.as_str()))
        .collect();
    // The blank entry is gone and the hints stay with their commands.
    assert_eq!(commands, [("ls", ""), ("pwd", "cd -")]);
    assert_eq!(kept, reply, "the conversation keeps the reply as it came");
}

#[test]
fn a_reply_that_is_no_step_says_what_is_wrong_with_it() {
    for (reply, problem) in [
        ("I will list the files.", "it holds no JSON object"),
        (
            r#"{"done": false, "commands": ["", "  "]}"#,
            "`done` is false and `commands` names no command",
        ),
        (
            r#"{"done": false, "commands": "ls"}"#,
            "`commands` must be an array of strings",
        ),
        (r#"{"done": "yes"}"#, "`done` must be true or false"),
    ] {
        assert_eq!(step::read(reply).expect_err(reply), problem);
    }
    assert!(
        step::read(r#"{"done": false, "commands": ["ls""#)
            .expect_err("cut off")
            .starts_with("its JSON cannot be read: ")
    );
    let (finished, _) = step::read(r#"{"done": true, "summary": "all set"}"#).expect("done");
    assert!(finished.done && finished.commands.is_empty());
    assert_eq!(finished.summary, "all set");
}

#[test]
fn the_report_has_the_shape_programs_written_against_3x_read() {
    let mut report = RunReport::new("jsonmode", "/repo");
    assert_eq!(
        serde_json::to_value(&report).unwrap(),
        json!({
            "schema_version": 1,
            "request": "jsonmode",
            "cwd": "/repo",
            "steps": null,
            "completed": false,
            "aborted": false,
        }),
        "no step ran: `steps` is null, as Go wrote a nil slice"
    );

    let ran = CommandReport {
        command: "echo hi".into(),
        decision: Decision::Allowed,
        reasons: Vec::new(),
        ran: true,
        exit_code: Some(0),
        output: "hi\n".into(),
        error: None,
    };
    let unconfirmed = CommandReport {
        command: "touch x$DUMMY_TOKEN".into(),
        decision: Decision::NeedsConfirm,
        reasons: vec!["references secret environment variable $DUMMY_TOKEN".into()],
        ran: false,
        exit_code: None,
        output: String::new(),
        error: None,
    };
    report.steps.push(StepReport {
        index: 1,
        message: "s1".into(),
        proposed_commands: vec![
            "echo hi".into(),
            "touch x$DUMMY_TOKEN".into(),
            "echo never".into(),
        ],
        commands: vec![ran.clone(), unconfirmed],
    });
    report.completed = true;
    report.summary = "all done".into();
    // The example of the 3.x report, field for field.
    assert_eq!(
        serde_json::to_value(&report).unwrap(),
        json!({
            "schema_version": 1,
            "request": "jsonmode",
            "cwd": "/repo",
            "steps": [{
                "index": 1,
                "message": "s1",
                "proposed_commands": ["echo hi", "touch x$DUMMY_TOKEN", "echo never"],
                "commands": [
                    {
                        "command": "echo hi",
                        "decision": "allowed",
                        "ran": true,
                        "exit_code": 0,
                        "output": "hi\n",
                    },
                    {
                        "command": "touch x$DUMMY_TOKEN",
                        "decision": "needs_confirm",
                        "reasons": ["references secret environment variable $DUMMY_TOKEN"],
                        "ran": false,
                    },
                ],
            }],
            "completed": true,
            "aborted": false,
            "summary": "all done",
        })
    );
    assert!(!report.has_failed_command());

    // A command that was stopped ran, and did not end well.
    report.steps[0].commands.push(CommandReport {
        command: "sleep 30".into(),
        exit_code: Some(130),
        output: String::new(),
        error: Some("interrupted".into()),
        ..ran
    });
    assert!(report.has_failed_command());
    assert_eq!(
        serde_json::to_value(&report.steps[0].commands[2]).unwrap(),
        json!({
            "command": "sleep 30",
            "decision": "allowed",
            "ran": true,
            "exit_code": 130,
            "error": "interrupted",
        })
    );
}
