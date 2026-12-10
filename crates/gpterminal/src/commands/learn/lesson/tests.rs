use serde_json::{Value, json};

use super::*;

fn exercise(check: Value) -> Value {
    json!({
        "task": "Create the file.",
        "setup": ["mkdir -p docs"],
        "check": check,
        "hints": ["Think of touch."],
        "solution": "touch docs/a.txt",
        "interactive": false,
    })
}

fn step(exercise: Value) -> Value {
    json!({
        "title": "Make a file",
        "explain": "Files hold **data**.",
        "example": {"command": "touch a.txt", "explain": "creates a.txt"},
        "exercise": exercise,
    })
}

fn lesson(steps: Vec<Value>) -> String {
    json!({
        "title": "Files",
        "summary": "Make files.",
        "steps": steps,
        "recap": "- `touch` creates",
    })
    .to_string()
}

fn check_of(check: Value) -> Result<Check, String> {
    let parsed = parse(&lesson(vec![step(exercise(check))]))?;
    Ok(parsed.lesson.steps[0]
        .exercise
        .as_ref()
        .expect("the step has its exercise")
        .check
        .clone())
}

#[test]
fn a_lesson_is_read_from_bare_json_a_fence_or_after_prose() {
    let bare = lesson(vec![step(Value::Null)]);
    let expected = parse(&bare).expect("bare JSON");
    assert_eq!(expected.lesson.title, "Files");
    assert_eq!(expected.lesson.steps.len(), 1);
    assert_eq!(expected.steps_left_out, 0);
    let example = expected.lesson.steps[0].example.as_ref().expect("example");
    assert_eq!(example.command, "touch a.txt");

    let fenced = format!("Here is the lesson.\n\n```json\n{bare}\n```\nEnjoy.");
    assert_eq!(parse(&fenced), Ok(expected.clone()));
    let after_prose = format!("Sure, the lesson:\n{bare}");
    assert_eq!(parse(&after_prose), Ok(expected));
}

#[test]
fn a_reply_that_is_no_lesson_is_refused_with_the_reason() {
    assert_eq!(
        parse("I cannot help with that."),
        Err("it holds no JSON object".to_owned())
    );
    let cut_off = parse(r#"{"title": "Files", "steps": [{"title": "#).unwrap_err();
    assert!(
        cut_off.starts_with("its JSON cannot be read: "),
        "{cut_off}"
    );
    assert_eq!(
        parse(r#"["title", "steps"]"#),
        Err("the reply is not a JSON object".to_owned())
    );
    assert_eq!(
        parse(r#"{"title": "Files", "steps": []}"#),
        Err("it has no `steps`".to_owned())
    );
    assert_eq!(
        parse(r#"{"steps": [{"title": "a", "explain": "b"}]}"#),
        Err("`title` is missing".to_owned())
    );
}

#[test]
fn a_reply_far_larger_than_a_lesson_is_not_parsed() {
    let mut huge = lesson(vec![step(Value::Null)]);
    huge.push_str(&" ".repeat(MAX_REPLY_BYTES));
    assert_eq!(
        parse(&huge),
        Err("it is longer than 256 KB, far more than a lesson takes".to_owned())
    );
}

#[test]
fn a_step_that_breaks_a_rule_is_left_out_and_the_others_stay() {
    let good = step(Value::Null);
    let no_explanation = json!({"title": "Empty"});
    let long_title = json!({"title": "t".repeat(MAX_TITLE_CHARS + 1), "explain": "x"});
    let bell = json!({"title": "Ring", "explain": "a \u{7} bell"});
    let broken = vec![no_explanation, long_title, bell];
    let parsed = parse(&lesson(vec![
        broken[0].clone(),
        good,
        broken[1].clone(),
        broken[2].clone(),
    ]))
    .expect("one step");
    assert_eq!(parsed.lesson.steps.len(), 1);
    assert_eq!(parsed.lesson.steps[0].title, "Make a file");
    assert_eq!(parsed.steps_left_out, 3);
    assert_eq!(
        parse(&lesson(broken)),
        Err(
            "none of its steps can be used (step 1: `explain` is missing; step 2: `title` is \
             longer than 120 characters; step 3: `explain` holds a control character)"
                .to_owned()
        )
    );
}

#[test]
fn a_lesson_with_no_usable_step_is_refused_and_says_why() {
    let reply = lesson(vec![json!({"title": "Empty"}), json!("not a step")]);
    assert_eq!(
        parse(&reply),
        Err(
            "none of its steps can be used (step 1: `explain` is missing; step 2: it is not a \
             JSON object)"
                .to_owned()
        )
    );
}

#[test]
fn steps_past_the_twelfth_are_left_out() {
    let parsed = parse(&lesson(vec![step(Value::Null); MAX_STEPS + 3])).expect("a lesson");
    assert_eq!(parsed.lesson.steps.len(), MAX_STEPS);
    // Every step past the last is counted, not the cut as one.
    assert_eq!(parsed.steps_left_out, 3);

    let mut written = vec![json!({"title": "Empty"})];
    written.extend(vec![step(Value::Null); 499]);
    let parsed = parse(&lesson(written)).expect("a lesson");
    assert_eq!(parsed.lesson.steps.len(), MAX_STEPS);
    assert_eq!(parsed.steps_left_out, 500 - MAX_STEPS);
}

#[test]
fn optional_members_may_be_absent_null_or_loosely_typed() {
    let bare = json!({"title": "Concept", "explain": "Only words."});
    let loose = json!({
        "title": "Loose",
        "explain": "Words.",
        "example": {"command": "", "explain": "nothing to show"},
        "exercise": {
            "task": "Do it.",
            "setup": "mkdir docs",
            "check": {"type": "exit_code", "code": "0"},
            "solution": "true",
            "interactive": "TRUE",
        },
    });
    let parsed = parse(&lesson(vec![bare, loose])).expect("a lesson");
    assert_eq!(parsed.steps_left_out, 0);
    let concept = &parsed.lesson.steps[0];
    assert_eq!((&concept.example, &concept.exercise), (&None, &None));
    let loose = &parsed.lesson.steps[1];
    assert_eq!(loose.example, None, "an example without a command is none");
    assert_eq!(
        loose.exercise,
        Some(Exercise {
            task: "Do it.".to_owned(),
            setup: vec!["mkdir docs".to_owned()],
            check: Check::ExitCode { code: 0 },
            hints: Vec::new(),
            solution: "true".to_owned(),
            interactive: true,
        })
    );
}

#[test]
fn every_check_type_is_read_and_an_unknown_one_refused() {
    assert_eq!(
        check_of(json!({"type": "exit_code", "code": 2})),
        Ok(Check::ExitCode { code: 2 })
    );
    assert_eq!(
        check_of(json!({"type": "output_contains", "text": "a.txt"})),
        Ok(Check::OutputContains {
            text: "a.txt".to_owned()
        })
    );
    assert_eq!(
        check_of(json!({"type": "file_exists", "path": "docs/a.txt"})),
        Ok(Check::FileExists {
            path: "docs/a.txt".to_owned()
        })
    );
    assert_eq!(
        check_of(json!({"type": "file_contains", "path": "./a.txt", "text": "hi"})),
        Ok(Check::FileContains {
            path: "./a.txt".to_owned(),
            text: "hi".to_owned()
        })
    );
    assert_eq!(
        check_of(json!({"type": "command", "run": "test -f a.txt"})),
        Ok(Check::Command {
            run: "test -f a.txt".to_owned()
        })
    );
    assert_eq!(check_of(json!({"type": "judge"})), Ok(Check::Judge));

    let refused = |check: Value, problem: &str| {
        assert_eq!(
            check_of(check),
            Err(format!("none of its steps can be used (step 1: {problem})"))
        );
    };
    refused(
        json!({"type": "regex", "pattern": ".*"}),
        "`check.type` is `regex`, which is not a check type",
    );
    refused(json!({}), "`check.type` is missing");
    refused(json!({"type": "command"}), "`check.run` is missing");
    refused(
        json!({"type": "exit_code", "code": 256}),
        "`check.code` is not an exit status from 0 to 255",
    );
    refused(
        json!({"type": "exit_code", "code": -1}),
        "`check.code` is not an exit status from 0 to 255",
    );
    refused(
        json!({"type": "file_exists", "path": "p".repeat(MAX_PATH_CHARS + 1)}),
        "`check.path` is longer than 300 characters",
    );
}

#[test]
fn a_check_path_that_leaves_the_practice_directory_is_refused_when_read() {
    for path in ["../x", "docs/../../x", "/etc/passwd", "~/notes.txt"] {
        for check in [
            json!({"type": "file_exists", "path": path}),
            json!({"type": "file_contains", "path": path, "text": "root"}),
        ] {
            assert_eq!(
                check_of(check),
                Err(format!(
                    "none of its steps can be used (step 1: `check.path` is `{path}`, which \
                     leaves the practice directory)"
                ))
            );
        }
    }
}

#[test]
fn an_exercise_is_held_to_its_limits() {
    let with = |change: fn(&mut Value)| {
        let mut exercise = exercise(json!({"type": "judge"}));
        change(&mut exercise);
        parse(&lesson(vec![step(exercise)]))
    };
    let refused = |parsed: Result<Parsed, String>, problem: &str| {
        assert_eq!(
            parsed,
            Err(format!("none of its steps can be used (step 1: {problem})"))
        );
    };

    refused(
        with(|exercise| exercise["setup"] = json!(vec!["true"; MAX_SETUP_LINES + 1])),
        "`setup` has more than 20 lines",
    );
    refused(
        with(|exercise| exercise["setup"] = json!(["x".repeat(MAX_LINE_CHARS + 1)])),
        "`setup[0]` is longer than 1000 characters",
    );
    refused(
        with(|exercise| exercise["setup"] = json!(["true", 7])),
        "`setup[1]` is not text",
    );
    refused(
        with(|exercise| exercise["solution"] = json!("")),
        "`solution` is missing",
    );
    refused(
        with(|exercise| exercise["task"] = Value::Null),
        "`task` is missing",
    );
    refused(
        with(|exercise| exercise["check"] = Value::Null),
        "`check` is missing",
    );
    refused(
        with(|exercise| exercise["interactive"] = json!(1)),
        "`interactive` is neither true nor false",
    );
    refused(
        with(|exercise| {
            exercise["interactive"] = json!(true);
            exercise["check"] = json!({"type": "output_contains", "text": "x"});
        }),
        "an interactive exercise has no captured output for `output_contains` to read",
    );

    let many_hints = with(|exercise| exercise["hints"] = json!(vec!["nudge"; MAX_HINTS + 4]))
        .expect("extra hints do not cost the step");
    let kept = &many_hints.lesson.steps[0].exercise.as_ref().unwrap().hints;
    assert_eq!(kept.len(), MAX_HINTS);
}

fn practice() -> (tempfile::TempDir, Workspace) {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = Workspace::new(dir.path()).expect("workspace");
    (dir, workspace)
}

const NOTHING: Attempt<'static> = Attempt {
    exit_code: 0,
    output: "",
};

#[test]
fn the_local_checks_decide_by_themselves() {
    let (dir, practice) = practice();
    let exit = Check::ExitCode { code: 3 };
    let ended_with = |exit_code| Attempt {
        exit_code,
        output: "",
    };
    assert_eq!(
        exit.settle(&ended_with(3), &practice),
        Some(Settled::Passed)
    );
    assert_eq!(
        exit.settle(&ended_with(0), &practice),
        Some(Settled::Failed)
    );

    let printed = Check::OutputContains {
        text: "docs/a.txt".to_owned(),
    };
    let saying = |output| Attempt {
        exit_code: 0,
        output,
    };
    assert_eq!(
        printed.settle(&saying("docs/\ndocs/a.txt\n"), &practice),
        Some(Settled::Passed)
    );
    assert_eq!(
        printed.settle(&saying("docs/\n"), &practice),
        Some(Settled::Failed)
    );

    let exists = Check::FileExists {
        path: "docs/a.txt".to_owned(),
    };
    let contains = Check::FileContains {
        path: "docs/a.txt".to_owned(),
        text: "hello".to_owned(),
    };
    assert_eq!(exists.settle(&NOTHING, &practice), Some(Settled::Failed));
    assert_eq!(contains.settle(&NOTHING, &practice), Some(Settled::Failed));
    std::fs::create_dir(dir.path().join("docs")).unwrap();
    std::fs::write(dir.path().join("docs/a.txt"), "well, hello there\n").unwrap();
    assert_eq!(exists.settle(&NOTHING, &practice), Some(Settled::Passed));
    assert_eq!(contains.settle(&NOTHING, &practice), Some(Settled::Passed));
    std::fs::write(dir.path().join("docs/a.txt"), "goodbye\n").unwrap();
    assert_eq!(contains.settle(&NOTHING, &practice), Some(Settled::Failed));
    // A directory is there, and holds no text.
    let directory = Check::FileContains {
        path: "docs".to_owned(),
        text: "a.txt".to_owned(),
    };
    assert_eq!(directory.settle(&NOTHING, &practice), Some(Settled::Failed));
}

#[test]
fn a_command_or_the_model_decides_the_other_checks() {
    let (dir, practice) = practice();
    std::fs::write(dir.path().join("a.txt"), "").unwrap();
    let command = Check::Command {
        run: "test -f a.txt".to_owned(),
    };
    assert_eq!(command.settle(&NOTHING, &practice), None);
    assert_eq!(Check::Judge.settle(&NOTHING, &practice), None);
}

#[test]
fn a_check_refuses_a_path_that_is_written_to_leave_the_directory() {
    let (dir, practice) = practice();
    let outside = dir.path().parent().unwrap().join("gptlearn-outside.txt");
    for path in [
        "../gptlearn-outside.txt".to_owned(),
        outside.to_string_lossy().into_owned(),
        "~/x".to_owned(),
    ] {
        let unverifiable = Some(Settled::Unverifiable(format!(
            "its path `{path}` leads outside the practice directory"
        )));
        let exists = Check::FileExists { path: path.clone() };
        assert_eq!(exists.settle(&NOTHING, &practice), unverifiable);
        let contains = Check::FileContains {
            path,
            text: "x".to_owned(),
        };
        assert_eq!(contains.settle(&NOTHING, &practice), unverifiable);
    }
}

// Making a symbolic link needs a privilege on Windows that a test run does
// not have.
#[cfg(unix)]
#[test]
fn a_check_refuses_a_path_that_a_link_leads_out_of_the_directory() {
    let (dir, practice) = practice();
    let elsewhere = tempfile::tempdir().expect("tempdir");
    std::fs::write(elsewhere.path().join("secret.txt"), "token\n").unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), dir.path().join("out")).unwrap();
    std::os::unix::fs::symlink(
        elsewhere.path().join("secret.txt"),
        dir.path().join("link.txt"),
    )
    .unwrap();

    for path in ["out/secret.txt", "link.txt"] {
        let unverifiable = Some(Settled::Unverifiable(format!(
            "its path `{path}` leads outside the practice directory"
        )));
        let exists = Check::FileExists {
            path: path.to_owned(),
        };
        assert_eq!(exists.settle(&NOTHING, &practice), unverifiable);
        let contains = Check::FileContains {
            path: path.to_owned(),
            text: "token".to_owned(),
        };
        assert_eq!(contains.settle(&NOTHING, &practice), unverifiable);
    }

    // A link that stays inside is followed.
    std::fs::write(dir.path().join("real.txt"), "inside\n").unwrap();
    std::os::unix::fs::symlink("real.txt", dir.path().join("alias.txt")).unwrap();
    let inside = Check::FileContains {
        path: "alias.txt".to_owned(),
        text: "inside".to_owned(),
    };
    assert_eq!(inside.settle(&NOTHING, &practice), Some(Settled::Passed));
}

#[test]
fn the_document_has_every_step_with_its_example_task_and_solution() {
    let mut with_backticks = exercise(json!({"type": "judge"}));
    with_backticks["solution"] = json!("echo ```fence```");
    let parsed = parse(&lesson(vec![step(Value::Null), step(with_backticks)])).unwrap();
    assert_eq!(
        parsed.lesson.document(),
        "# Files\n\
         \n\
         Make files.\n\
         \n\
         ## 1. Make a file\n\
         \n\
         Files hold **data**.\n\
         \n\
         ```sh\ntouch a.txt\n```\n\
         \n\
         creates a.txt\n\
         \n\
         ## 2. Make a file\n\
         \n\
         Files hold **data**.\n\
         \n\
         ```sh\ntouch a.txt\n```\n\
         \n\
         creates a.txt\n\
         \n\
         **Try it:** Create the file.\n\
         \n\
         **Solution:**\n\
         \n\
         ````sh\necho ```fence```\n````\n\
         \n\
         ## Recap\n\
         \n\
         - `touch` creates\n"
    );
}

#[test]
fn a_saved_lesson_reads_back_as_it_was() {
    let parsed = parse(&lesson(vec![
        step(exercise(
            json!({"type": "file_exists", "path": "docs/a.txt"}),
        )),
        step(Value::Null),
    ]))
    .unwrap();
    let saved = serde_json::to_string(&parsed.lesson).unwrap();
    assert!(saved.contains(r#""check":{"type":"file_exists","path":"docs/a.txt"}"#));
    assert_eq!(
        serde_json::from_str::<Lesson>(&saved).unwrap(),
        parsed.lesson
    );
}

fn runs(setup: &[&str], check: Check) -> Exercise {
    Exercise {
        task: "Do it.".to_owned(),
        setup: setup.iter().map(|line| (*line).to_owned()).collect(),
        check,
        hints: Vec::new(),
        solution: "true".to_owned(),
        interactive: false,
    }
}

fn command(run: &str) -> Check {
    Check::Command {
        run: run.to_owned(),
    }
}

#[test]
fn an_exercise_whose_lines_reach_outside_or_are_blocked_is_refused() {
    let posix = Policy::new(gpterminal_exec::Dialect::Posix);
    for (exercise, why) in [
        (
            runs(&["mkdir docs", "touch ~/pwned_by_setup"], Check::Judge),
            "its setup reaches outside the practice directory: `~/pwned_by_setup`",
        ),
        (
            runs(&["printf x > ../../escaped.txt"], Check::Judge),
            "its setup reaches outside the practice directory: `../../escaped.txt`",
        ),
        (
            runs(&["mv ~/a.txt ."], Check::Judge),
            "its setup reaches outside the practice directory: `~/a.txt`",
        ),
        (
            runs(&["mkdir docs"], command("rm -f ~/victim.txt")),
            "its check reaches outside the practice directory: `~/victim.txt`",
        ),
        (
            runs(&["ln -sf /dev/null ~/.zsh_history"], Check::Judge),
            "its setup reaches outside the practice directory: `~/.zsh_history`",
        ),
        (
            runs(&["rm -rf /"], Check::Judge),
            "its setup needs a command the safety policy blocks: `rm -rf /`",
        ),
    ] {
        assert_eq!(exercise.vet(&posix).map(|_| ()), Err(why.to_owned()));
    }
}

#[test]
fn lines_that_may_do_more_than_read_are_known_on_every_shell() {
    use gpterminal_exec::Dialect;

    let posix = Policy::new(Dialect::Posix);
    let reads_only = |exercise: Exercise, policy: &Policy| {
        exercise
            .vet(policy)
            .unwrap_or_else(|why| panic!("{why}"))
            .reads_only()
    };
    // What the policy can tell only reads runs unasked.
    assert!(reads_only(
        runs(&["ls"], command("test -f backup.tar.gz")),
        &posix
    ));
    assert!(reads_only(
        runs(&[], command("grep -q hello a.txt")),
        &posix
    ));
    // Setup writes files; a line whose effects the policy cannot see, such
    // as a configuration written to the home directory, is not taken to stay
    // in the practice directory either.
    for exercise in [
        runs(
            &["mkdir -p docs", "printf 'hello\\n' > docs/a.txt"],
            command("tar -tzf backup.tar.gz | grep -q 'docs/a.txt'"),
        ),
        runs(&["git config --global user.name x"], Check::Judge),
        runs(&["echo x | crontab -"], Check::Judge),
        runs(&[], command("git config --global user.name x")),
    ] {
        assert!(!reads_only(exercise, &posix));
    }

    // PowerShell and cmd want nearly every line confirmed: the exercise is
    // still offered, and its lines are the learner's to allow.
    let powershell = Policy::new(Dialect::PowerShell);
    assert!(!reads_only(
        runs(
            &[
                "New-Item -ItemType Directory docs",
                "Set-Content docs/a.txt hello"
            ],
            command("Test-Path docs/a.txt"),
        ),
        &powershell
    ));
    assert!(reads_only(
        runs(&[], command("Test-Path docs/a.txt")),
        &powershell
    ));
    let cmd = Policy::new(Dialect::Cmd);
    assert!(!reads_only(
        runs(&["mkdir docs", "echo hello > a.txt"], Check::Judge),
        &cmd
    ));
}
