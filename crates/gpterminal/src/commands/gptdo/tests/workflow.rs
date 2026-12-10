use crossterm::event::KeyCode;
use gpterminal_core::session::Conversation;
use gpterminal_exec::Decision;
use gpterminal_ui::Capture;
use serde_json::{Value, json};

use super::super::*;
use crate::commands::run::testing::{Bench, denied_line, exit, pipe, status, terminal};

fn args(session: Option<&str>, yes: bool, json: bool) -> GptdoArgs {
    GptdoArgs {
        request: vec!["tidy".into(), "up".into()],
        session: session.map(str::to_owned),
        yes,
        json,
    }
}

fn step(commands: &[&str]) -> String {
    json!({ "message": "next", "done": false, "commands": commands }).to_string()
}

fn done(summary: &str) -> String {
    json!({ "message": "finished", "done": true, "commands": [], "summary": summary }).to_string()
}

/// Runs `gptdo` the way the command does, in `bench`'s scratch directory.
async fn run_in(bench: &Bench, args: &GptdoArgs) -> (anyhow::Result<Ended>, RunReport) {
    let cwd = bench.scratch_dir();
    let mut report = RunReport::new("tidy up", &cwd.to_string_lossy());
    let ended = start(
        &bench.ctx,
        &bench.client(),
        args,
        "tidy up",
        cwd,
        &mut report,
    )
    .await;
    (ended, report)
}

fn stored(bench: &Bench, name: &str) -> Value {
    let file = bench
        .dir()
        .join("state")
        .join("sessions")
        .join(format!("{name}.json"));
    serde_json::from_str(&std::fs::read_to_string(file).expect("the session file")).unwrap()
}

#[tokio::test]
async fn a_json_run_runs_what_is_allowed_and_reports_the_rest() {
    let bench = Bench::with(Capture::new(pipe(), pipe()), |env| {
        env.with("OPENAI_API_KEY", "sk-test-0123456789abcdefghij")
    });
    let victim = bench.scratch("victim");
    std::fs::write(&victim, "kept").unwrap();
    let remove = format!("rm -rf {}", victim.display());
    bench.replies(step(&[
        "printf 'key sk-test-0123456789abcdefghij'",
        &remove,
        "echo never",
    ]));
    let marker = bench.scratch("denied-ran");
    bench.replies(step(&[&denied_line(&marker)]));
    bench.replies(done("nothing more to do"));

    let (ended, mut report) = run_in(&bench, &args(None, false, true)).await;
    assert_eq!(ended.expect("the run ends"), Ended::Completed);
    report.mask(&bench.ctx.redactor);
    assert!(
        victim.exists(),
        "confirmation was needed and nobody gave it"
    );
    assert!(!marker.exists());
    assert_eq!(bench.out(), "", "standard output is the report's alone");

    let document = serde_json::to_value(&report).unwrap();
    assert_eq!(document["schema_version"], 1);
    assert_eq!(document["completed"], true);
    assert_eq!(document["aborted"], false);
    assert_eq!(document["summary"], "nothing more to do");
    assert!(document.get("error").is_none());
    let first = &document["steps"][0];
    assert_eq!(first["index"], 1);
    assert_eq!(first["proposed_commands"].as_array().unwrap().len(), 3);
    let commands = first["commands"].as_array().unwrap();
    assert_eq!(commands.len(), 2, "nothing after the command that stopped");
    assert_eq!(
        commands[0],
        json!({
            "command": "printf 'key «REDACTED»'",
            "decision": "allowed",
            "ran": true,
            "exit_code": 0,
            "output": "key «REDACTED»",
        })
    );
    assert_eq!(commands[1]["decision"], "needs_confirm");
    assert_eq!(commands[1]["ran"], false);
    assert!(commands[1].get("exit_code").is_none());
    assert!(!commands[1]["reasons"].as_array().unwrap().is_empty());
    let denied = &document["steps"][1]["commands"][0];
    assert_eq!(denied["decision"], "denied");
    assert_eq!(denied["ran"], false);

    // What the model was told, and never the secret.
    let told: Vec<String> = bench
        .fake
        .requests()
        .iter()
        .map(|request| request.messages.last().unwrap().text().into_owned())
        .collect();
    assert!(told[1].contains("Command executed.\nCommand: printf"));
    assert!(told[1].contains("Exit code: 0\nOutput:\nkey «REDACTED»\nStatus: success"));
    assert!(told[1].contains("nobody can be asked"), "{}", told[1]);
    assert!(told[1].contains("The rest of this batch was not run: 1 more."));
    assert!(told[2].contains("Command DENIED by local security policy"));
    assert!(told[2].contains("Do not retry this command."));
    assert!(!told.concat().contains("sk-test-0123456789abcdefghij"));
}

#[tokio::test]
async fn yes_runs_what_needs_confirmation_and_a_failed_command_ends_the_batch() {
    let bench = Bench::unattended();
    let victim = bench.scratch("victim");
    std::fs::write(&victim, "gone soon").unwrap();
    let remove = format!("rm -rf {}", victim.display());
    bench.replies(step(&[&remove, "exit 3", "echo never"]));
    bench.replies(done(""));

    let (ended, report) = run_in(&bench, &args(None, true, true)).await;
    assert_eq!(ended.expect("the run ends"), Ended::Completed);
    assert!(!victim.exists());
    let commands = &report.steps[0].commands;
    assert_eq!(commands.len(), 2);
    assert_eq!(commands[0].decision, Decision::NeedsConfirm);
    assert!(commands[0].ran);
    assert_eq!(commands[1].exit_code, Some(3));
    assert!(report.has_failed_command());
    assert_eq!(
        status(conclude_report(&bench.ctx, report, Ok(Ended::Completed)).unwrap()),
        exit(1),
        "a command failed"
    );
    assert!(bench.out().starts_with("{\n  \"schema_version\": 1,"));
}

#[tokio::test]
async fn a_report_is_printed_for_a_run_that_never_started() {
    let bench = Bench::unattended();
    let report = RunReport::new("tidy up", "/work");
    let failed = conclude_report(
        &bench.ctx,
        report,
        Err(anyhow::anyhow!("no API key configured for openai")),
    );
    assert!(failed.is_err(), "the error still reaches standard error");
    let document: Value = serde_json::from_str(&bench.out()).expect("one JSON document");
    assert_eq!(
        document,
        json!({
            "schema_version": 1,
            "request": "tidy up",
            "cwd": "/work",
            "steps": null,
            "completed": false,
            "aborted": true,
            "error": "no API key configured for openai",
        })
    );
}

#[tokio::test]
async fn always_covers_allowed_commands_and_never_one_that_needs_confirmation() {
    // `a` at the first command; Enter at the one that needs confirmation.
    let bench = Bench::at_terminal(&[KeyCode::Char('a'), KeyCode::Enter]);
    let (first, second, victim) = (
        bench.scratch("first"),
        bench.scratch("second"),
        bench.scratch("victim"),
    );
    std::fs::write(&victim, "kept").unwrap();
    bench.replies(step(&[
        &format!("touch {}", first.display()),
        &format!("touch {}", second.display()),
        &format!("rm -rf {}", victim.display()),
    ]));
    bench.replies(done("stopped short"));

    let (ended, _) = run_in(&bench, &args(Some("auto"), false, false)).await;
    assert_eq!(ended.expect("the run ends"), Ended::Completed);
    assert!(first.exists() && second.exists());
    assert!(victim.exists(), "Enter is not a yes, and neither was `a`");
    let err = bench.err();
    assert_eq!(err.matches("Run it?  [").count(), 2, "{err}");
    assert!(
        err.contains("[a] always, for allowed commands in this run"),
        "{err}"
    );
    assert!(bench.last_question().contains("Command rejected by user."));
    assert_eq!(bench.out(), "stopped short\n");
    assert_eq!(stored(&bench, "auto")["gptdo"]["auto_approve"], true);
}

#[tokio::test]
async fn quitting_ends_the_run_and_a_run_without_a_terminal_never_starts() {
    let bench = Bench::at_terminal(&[KeyCode::Char('q')]);
    let marker = bench.scratch("ran");
    bench.replies(step(&[&format!("touch {}", marker.display())]));
    let (ended, _) = run_in(&bench, &args(None, false, false)).await;
    assert_eq!(ended.expect("the run ends"), Ended::Quit);
    assert_eq!(status(Ended::Quit.exit_code()), exit(1));
    assert!(!marker.exists());
    assert_eq!(
        bench.fake.requests().len(),
        1,
        "no second plan was asked for"
    );

    let unattended = Bench::unattended();
    let (refused, _) = run_in(&unattended, &args(None, false, false)).await;
    let refused = refused
        .expect_err("nobody to ask")
        .downcast::<Failure>()
        .unwrap();
    assert_eq!(
        refused.message(),
        "there is no terminal to approve commands on"
    );
    assert!(refused.hint().unwrap().contains("--yes"));
    assert!(
        unattended.fake.requests().is_empty(),
        "nothing was paid for"
    );
}

#[tokio::test]
async fn an_unusable_plan_is_asked_for_again_once_and_then_ends_the_run() {
    let bench = Bench::unattended();
    bench.replies("Sure, I will tidy up.");
    bench.replies(done("tidy"));
    let (ended, _) = run_in(&bench, &args(None, true, false)).await;
    assert_eq!(ended.expect("the second answer is used"), Ended::Completed);
    let corrective = bench.last_question();
    assert!(
        corrective.contains("That reply could not be used: it holds no JSON object"),
        "{corrective}"
    );

    let bench = Bench::unattended();
    bench.replies("no");
    bench.replies("still no");
    let (ended, _) = run_in(&bench, &args(None, true, false)).await;
    let failed = ended
        .expect_err("two bad answers")
        .downcast::<Failure>()
        .unwrap();
    assert_eq!(
        failed.message(),
        "the model's plan cannot be used: it holds no JSON object"
    );
}

#[tokio::test]
async fn a_lone_cd_moves_the_commands_that_follow() {
    let bench = Bench::unattended();
    let child = bench.scratch("child");
    std::fs::create_dir(&child).unwrap();
    bench.replies(step(&["cd child", "pwd", "cd missing", "echo never"]));
    bench.replies(done(""));

    let (ended, report) = run_in(&bench, &args(Some("moves"), true, false)).await;
    assert_eq!(ended.expect("the run ends"), Ended::Completed);
    assert_eq!(bench.out(), format!("{}\n", child.display()));
    let commands = &report.steps[0].commands;
    assert_eq!(commands.len(), 3);
    assert_eq!(commands[2].exit_code, Some(1));
    assert!(commands[2].output.starts_with("cd: "));
    let told = bench.last_question();
    assert!(
        told.contains(&format!(
            "Command: cd child\nWorking directory before: {}\nWorking directory after: {}\n",
            bench.scratch_dir().display(),
            child.display()
        )),
        "{told}"
    );
    assert_eq!(
        stored(&bench, "moves")["gptdo"]["cwd"],
        child.to_string_lossy().as_ref(),
        "a resumed run starts where this one stood"
    );
}

#[tokio::test]
async fn the_session_is_written_after_every_command() {
    let bench = Bench::unattended();
    let snapshot = bench.scratch("snapshot.json");
    let session_file = bench.dir().join("state").join("sessions").join("work.json");
    // The second command copies the session as it is while the batch is
    // still under way.
    bench.replies(step(&[
        "echo one",
        &format!("cp {} {}", session_file.display(), snapshot.display()),
    ]));
    bench.replies(done("copied"));
    let (ended, _) = run_in(&bench, &args(Some("work"), true, false)).await;
    assert_eq!(ended.expect("the run ends"), Ended::Completed);

    let midway: Value = serde_json::from_str(&std::fs::read_to_string(snapshot).unwrap()).unwrap();
    let messages = midway["gptdo"]["messages"].as_array().unwrap();
    let roles: Vec<&str> = messages
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["system", "user", "assistant", "user"]);
    let pending = messages[3]["content"].as_str().unwrap();
    assert!(pending.contains("Command: echo one"), "{pending}");
    assert!(pending.ends_with(step::BATCH_INTERRUPTED), "{pending}");
    assert_eq!(midway["gptdo"]["completed"], false);

    let finished = stored(&bench, "work");
    assert_eq!(finished["kind"], "gptdo");
    assert_eq!(finished["gptdo"]["request"], "tidy up");
    assert_eq!(finished["gptdo"]["completed"], true);
    assert_eq!(finished["gptdo"]["summary"], "copied");
    let roles: Vec<&str> = finished["gptdo"]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["system", "user", "assistant", "user", "assistant"]);
}

#[tokio::test]
async fn a_name_that_holds_something_else_is_not_overwritten() {
    let bench = Bench::unattended();
    let store = SessionStore::new(&bench.ctx.paths, bench.ctx.clock.clone());
    let mut chat = Session::<Message>::new("keep", SessionData::Chat(Conversation::default()));
    store.save(&mut chat).unwrap();
    let (refused, _) = run_in(&bench, &args(Some("keep"), true, false)).await;
    let refused = refused.expect_err("a chat session has the name");
    assert!(
        refused.to_string().contains("is a chat session"),
        "{refused}"
    );
    assert_eq!(stored(&bench, "keep")["kind"], "chat");

    // A run that is not finished is not replaced either.
    bench.replies(step(&["exit 1"]));
    let (stopped, _) = run_in(&bench, &args(Some("half"), true, false)).await;
    assert!(stopped.is_err(), "the scripted model has no second answer");
    let (refused, _) = run_in(&bench, &args(Some("half"), true, false)).await;
    let refused = refused
        .expect_err("unfinished")
        .downcast::<Failure>()
        .unwrap();
    assert_eq!(
        refused.message(),
        "session \"half\" holds a run that is not finished"
    );
    assert!(refused.hint().unwrap().contains("gpterminal resume half"));
}

fn saved_run(bench: &Bench, name: &str, run: GptDoRun<Message>) -> Session<Message> {
    let store = SessionStore::new(&bench.ctx.paths, bench.ctx.clock.clone());
    let mut session = Session::new(name, SessionData::GptDo(run));
    store.save(&mut session).unwrap();
    store.load(name).unwrap()
}

#[tokio::test]
async fn a_resumed_run_goes_on_from_its_saved_state() {
    let bench = Bench::at_terminal(&[KeyCode::Enter]);
    let child = bench.scratch("child");
    std::fs::create_dir(&child).unwrap();
    let session = saved_run(
        &bench,
        "later",
        GptDoRun {
            request: "tidy up".into(),
            // The shape 3.x wrote, with its own instructions.
            messages: vec![
                Message::system("You are GPTerminal's AI command executor."),
                Message::user("tidy up"),
                Message::assistant(step(&["cd child"])),
                Message::user("Command executed.\nCommand: cd child\n"),
            ],
            cwd: child.to_string_lossy().into_owned(),
            auto_approve: true,
            completed: false,
            summary: String::new(),
        },
    );
    bench.replies(step(&["pwd", "sudo true"]));
    bench.replies(done("resumed and done"));

    let saved = unfinished(&bench.ctx, &session)
        .unwrap()
        .expect("unfinished");
    let code = resume_with(&bench.ctx, &bench.client(), session, saved)
        .await
        .expect("the run ends");
    assert_eq!(status(code), exit(0));
    assert_eq!(
        bench.out(),
        format!("{}\nresumed and done\n", child.display())
    );
    let err = bench.err();
    assert!(err.contains("- resuming later: tidy up"), "{err}");
    assert!(
        err.contains("commands the policy allows run without asking, as chosen earlier"),
        "{err}"
    );
    assert!(err.contains("Step 2"), "numbering goes on: {err}");
    // The saved choice covers `pwd`; `sudo true` is asked about, and Enter
    // is not a yes.
    assert_eq!(err.matches("Run it?  [").count(), 1, "{err}");
    let first = &bench.fake.requests()[0];
    assert_eq!(first.messages.len(), 4, "the saved conversation, unchanged");
    assert_eq!(stored(&bench, "later")["gptdo"]["completed"], true);
}

#[tokio::test]
async fn a_finished_run_says_how_it_ended_and_a_lost_directory_is_an_error() {
    let bench = Bench::unattended();
    let finished = GptDoRun {
        request: "tidy up".into(),
        messages: Vec::new(),
        cwd: "/nowhere/at/all".into(),
        auto_approve: false,
        completed: true,
        summary: "everything is tidy".into(),
    };
    let session = saved_run(&bench, "past", finished.clone());
    assert!(unfinished(&bench.ctx, &session).unwrap().is_none());
    assert_eq!(bench.out(), "everything is tidy\n");
    assert!(
        bench
            .err()
            .contains("the run saved as past is complete; its summary:"),
        "{}",
        bench.err()
    );

    let quiet = saved_run(
        &bench,
        "quiet",
        GptDoRun {
            summary: String::new(),
            ..finished.clone()
        },
    );
    assert!(unfinished(&bench.ctx, &quiet).unwrap().is_none());
    assert!(
        bench
            .err()
            .contains("the run saved as quiet is complete; it left no summary")
    );

    let lost = saved_run(
        &bench,
        "lost",
        GptDoRun {
            completed: false,
            ..finished
        },
    );
    let refused = unfinished(&bench.ctx, &lost)
        .expect_err("the directory is gone")
        .downcast::<Failure>()
        .unwrap();
    assert_eq!(
        refused.message(),
        "the directory this run was working in is gone: /nowhere/at/all"
    );

    let chat = Session::<Message>::new("talk", SessionData::Chat(Conversation::default()));
    let wrong = unfinished(&bench.ctx, &chat).expect_err("not a gptdo session");
    assert_eq!(wrong.to_string(), "session \"talk\" is not a gptdo session");
}

#[tokio::test]
async fn a_command_with_a_mask_in_place_of_a_secret_is_not_run() {
    let bench = Bench::on(Capture::new(terminal(), pipe()));
    let marker = bench.scratch("ran");
    bench.replies(step(&[&format!("touch {} # «REDACTED»", marker.display())]));
    bench.replies(done(""));
    let (ended, report) = run_in(&bench, &args(None, true, false)).await;
    assert_eq!(ended.expect("the run ends"), Ended::Completed);
    assert!(!marker.exists());
    assert!(!report.steps[0].commands[0].ran);
    assert!(
        bench
            .last_question()
            .contains("stands for a secret that was hidden from you")
    );
}

#[tokio::test]
async fn a_working_directory_that_is_gone_is_reported_to_the_model_which_can_leave_it() {
    // 3.x reported a command that could not start as `ran: true` with exit
    // code -1 and no output.
    let bench = Bench::unattended();
    let scratch = bench.scratch_dir();
    bench.replies(step(&[
        "mkdir gone",
        "cd gone",
        "rmdir ../gone",
        "pwd",
        "echo never",
    ]));
    bench.replies(step(&[&format!("cd {}", scratch.display()), "pwd"]));
    bench.replies(done("back on solid ground"));

    let (ended, report) = run_in(&bench, &args(None, true, true)).await;
    assert_eq!(ended.expect("the run goes on"), Ended::Completed);
    let gone = scratch.join("gone");
    let commands = &report.steps[0].commands;
    assert_eq!(commands.len(), 4, "the batch stops at the command");
    assert!(commands[2].ran && commands[2].exit_code == Some(0));
    assert!(!commands[3].ran, "nothing was started");
    assert_eq!(commands[3].exit_code, None);
    let reason = commands[3].error.as_deref().expect("why it did not run");
    assert!(
        reason.starts_with(&format!(
            "cannot start in the working directory {}: ",
            gone.display()
        )),
        "{reason}"
    );
    assert!(!report.has_failed_command(), "none that ran failed");

    let told = &bench.fake.requests()[1];
    let told = told.messages.last().unwrap().text().into_owned();
    assert!(
        told.contains(&format!(
            "Command not run: no command can start in the working directory.\nCommand: pwd\n\
             Working directory: {}\nReason: ",
            gone.display()
        )),
        "{told}"
    );
    assert!(
        told.contains("The rest of this batch was not run: 1 more."),
        "{told}"
    );
    let left = &report.steps[1].commands;
    assert!(left[0].ran && left[1].ran);
    assert_eq!(left[1].output, format!("{}\n", scratch.display()));
}

#[tokio::test]
async fn the_report_stays_json_whatever_the_request_and_the_error_hold() {
    let hazards = "line \u{2028} override \u{202e} del \u{7f}\nbreak";
    let bench = Bench::unattended();
    let report = RunReport::new(hazards, "/work");
    let failed = conclude_report(&bench.ctx, report, Err(anyhow::anyhow!("{hazards}")));
    assert!(failed.is_err());
    let printed = bench.out();
    assert!(printed.contains("\\u2028"), "{printed:?}");
    let document: Value = serde_json::from_str(&printed).expect("one JSON document");
    assert_eq!(document["request"], hazards);
    assert_eq!(document["error"], hazards);
}

#[tokio::test]
async fn a_session_that_cannot_be_saved_after_the_last_step_is_reported() {
    // 3.x dropped this error in JSON mode: the run was complete, after all.
    let bench = Bench::unattended();
    let mut report = RunReport::new("tidy up", "/work");
    report.completed = true;
    let ended = conclude_report(
        &bench.ctx,
        report,
        Err(anyhow::anyhow!("cannot save the session: disk full")),
    );
    assert!(ended.is_err(), "the status is a failure");
    let document: Value = serde_json::from_str(&bench.out()).expect("one JSON document");
    assert_eq!(document["completed"], true);
    assert_eq!(document["aborted"], false);
    assert_eq!(document["error"], "cannot save the session: disk full");
}

#[tokio::test]
async fn y_approves_a_command_that_needs_confirmation() {
    let bench = Bench::at_terminal(&[KeyCode::Char('y')]);
    let victim = bench.scratch("victim");
    std::fs::write(&victim, "gone soon").unwrap();
    bench.replies(step(&[&format!("rm -rf {}", victim.display())]));
    bench.replies(done(""));
    let (ended, report) = run_in(&bench, &args(None, false, false)).await;
    assert_eq!(ended.expect("the run ends"), Ended::Completed);
    assert!(!victim.exists());
    assert_eq!(report.steps[0].commands[0].decision, Decision::NeedsConfirm);
    let err = bench.err();
    assert!(err.contains("Run it?  [y] yes  [N] no"), "{err}");
    assert!(!err.contains("[a] always"), "never offered for this: {err}");
}

#[tokio::test]
async fn a_finished_run_gives_its_name_to_the_next_one() {
    let bench = Bench::unattended();
    bench.replies(step(&["echo first"]));
    bench.replies(done("the first run"));
    let (ended, _) = run_in(&bench, &args(Some("again"), true, false)).await;
    assert_eq!(ended.expect("the run ends"), Ended::Completed);
    assert_eq!(stored(&bench, "again")["gptdo"]["summary"], "the first run");

    bench.replies(done("the second run"));
    let (ended, _) = run_in(&bench, &args(Some("again"), true, false)).await;
    assert_eq!(ended.expect("the name is free again"), Ended::Completed);
    let replaced = stored(&bench, "again");
    assert_eq!(replaced["gptdo"]["summary"], "the second run");
    assert_eq!(
        replaced["gptdo"]["messages"].as_array().unwrap().len(),
        3,
        "nothing of the first run is left in the conversation"
    );
}

#[tokio::test]
async fn neither_yes_nor_always_runs_a_command_the_policy_denies() {
    let with_yes = Bench::unattended();
    let marker = with_yes.scratch("ran");
    let denied = denied_line(&marker);
    assert_eq!(
        with_yes.executor().classify(&denied).decision(),
        Decision::Denied
    );
    with_yes.replies(step(&[&denied, "echo never"]));
    with_yes.replies(done(""));
    let (ended, report) = run_in(&with_yes, &args(None, true, true)).await;
    assert_eq!(ended.expect("the run ends"), Ended::Completed);
    assert!(!marker.exists(), "`--yes` does not answer for a denial");
    let commands = &report.steps[0].commands;
    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0].decision, Decision::Denied);
    assert!(!commands[0].ran);
    assert!(
        with_yes
            .last_question()
            .contains("Command DENIED by local security policy and not executed.")
    );

    // `a` at the first command, then nothing more is pressed.
    let always = Bench::at_terminal(&[KeyCode::Char('a')]);
    let (first, marker) = (always.scratch("first"), always.scratch("ran"));
    always.replies(step(&[
        &format!("touch {}", first.display()),
        &denied_line(&marker),
    ]));
    always.replies(done(""));
    let (ended, report) = run_in(&always, &args(None, false, false)).await;
    assert_eq!(ended.expect("the run ends"), Ended::Completed);
    assert!(first.exists(), "`a` ran the command it was pressed for");
    assert!(!marker.exists(), "and covers nothing the policy denies");
    assert!(!report.steps[0].commands[1].ran);
    let err = always.err();
    assert_eq!(err.matches("Run it?  [").count(), 1, "{err}");
    assert!(
        err.contains("not run: the safety policy blocks this command"),
        "{err}"
    );
}
