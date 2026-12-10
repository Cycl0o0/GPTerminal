//! A run on a captured terminal with a scripted provider: how it ends, what
//! is said about going on, and what its session file holds.

use std::fs;

use crossterm::event::{KeyCode, KeyEvent};
use gpterminal_agent::engine::{Agent, AgentOptions};
use gpterminal_agent::prompts::PLAN_APPROVED;
use gpterminal_ai::Message;
use gpterminal_ai::fake::Reply;
use gpterminal_core::session::{AgentRun, Session, SessionData};
use gpterminal_ui::Capture;

use super::*;
use crate::repl::testing::{Rig, pipe, refused, terminal};

const ON_A_TERMINAL_OR_NOT: Approvals = Approvals {
    yes: false,
    unattended: Unattended::EndTurn,
};

fn agent(rig: &Rig, inline: &Inline, max_steps: u32, name: Option<&str>) -> Agent {
    let options = AgentOptions {
        max_steps,
        auto_approve: false,
    };
    let mut agent = Agent::start("tidy the notes", options, rig.setup(inline.approver()));
    if let Some(name) = name {
        agent.engine_mut().name_session(name);
    }
    agent
}

fn saved_run(rig: &Rig, name: &str) -> AgentRun<Message> {
    let session: Session<Message> = rig.sessions().load(name).expect("the run is saved");
    match session.data {
        SessionData::Agent(run) => run,
        other => panic!("an agent session, not {:?}", other.kind()),
    }
}

#[tokio::test]
async fn a_finished_run_says_so_exits_0_and_is_saved_as_complete() {
    let rig = Rig::new(Capture::plain());
    fs::write(rig.project.path().join("notes.txt"), "a\nb\n").expect("write");
    rig.fake
        .reply(Reply::new().text("Reading the notes.").tool_call(
            "call-1",
            "read_file",
            r#"{"path":"notes.txt"}"#,
        ));
    rig.fake
        .reply(Reply::new().text("The notes are tidy.\n[AGENT_DONE]"));
    let inline = Inline::new(&rig.ctx, ON_A_TERMINAL_OR_NOT);
    let sessions = rig.sessions();
    let run = Run {
        ctx: &rig.ctx,
        inline: &inline,
        sessions: &sessions,
        unattended: ON_A_TERMINAL_OR_WITH_YES,
        agent: agent(&rig, &inline, 10, Some("tidy")),
    };

    let status = run.carry_out().await.expect("no error");

    assert_eq!(status, ExitCode::SUCCESS);
    assert!(
        rig.err().contains("objective done after 2 steps"),
        "{}",
        rig.err()
    );
    assert!(!rig.capture.out().contains("[AGENT_DONE]"));
    let run = saved_run(&rig, "tidy");
    assert!(run.completed);
    assert_eq!(run.step_count, 2);
    assert_eq!(run.summary, "The notes are tidy.");
    assert_eq!(run.cwd, rig.root().display().to_string());
}

#[tokio::test]
async fn the_step_limit_ends_a_run_with_1_and_says_how_to_go_on() {
    let rig = Rig::new(Capture::plain());
    fs::write(rig.project.path().join("notes.txt"), "a\n").expect("write");
    let reading = || Reply::new().tool_call("call-1", "read_file", r#"{"path":"notes.txt"}"#);
    rig.fake.reply(reading());
    rig.fake.reply(reading());
    let inline = Inline::new(&rig.ctx, ON_A_TERMINAL_OR_NOT);
    let sessions = rig.sessions();

    let named = Run {
        ctx: &rig.ctx,
        inline: &inline,
        sessions: &sessions,
        unattended: ON_A_TERMINAL_OR_WITH_YES,
        agent: agent(&rig, &inline, 1, Some("long")),
    };
    assert_eq!(
        named.carry_out().await.expect("no error"),
        ExitCode::FAILURE
    );
    assert!(
        rig.err()
            .contains("continue it with `gpterminal resume long`"),
        "{}",
        rig.err()
    );
    let run = saved_run(&rig, "long");
    assert!(!run.completed);
    assert_eq!(run.step_count, 1);

    let unnamed = Run {
        ctx: &rig.ctx,
        inline: &inline,
        sessions: &sessions,
        unattended: ON_A_TERMINAL_OR_WITH_YES,
        agent: agent(&rig, &inline, 1, None),
    };
    assert_eq!(
        unnamed.carry_out().await.expect("no error"),
        ExitCode::FAILURE
    );
    let err = rig.err();
    assert!(
        err.contains("this run has no session to resume: give it more with `--max-steps`"),
        "{err}"
    );
    assert_eq!(
        err.matches("continue it with").count(),
        1,
        "only the named run is offered to be continued: {err}"
    );
}

#[tokio::test]
async fn a_new_run_takes_the_name_of_a_finished_run_and_not_of_an_unfinished_one() {
    let rig = Rig::new(Capture::plain());
    let sessions = rig.sessions();
    let inline = Inline::new(&rig.ctx, ON_A_TERMINAL_OR_NOT);
    assert!(name_is_free(&sessions, "nightly").is_ok(), "a new name");

    rig.fake
        .reply(Reply::new().text("The first night is done."));
    let first = Run {
        ctx: &rig.ctx,
        inline: &inline,
        sessions: &sessions,
        unattended: ON_A_TERMINAL_OR_WITH_YES,
        agent: agent(&rig, &inline, 10, Some("nightly")),
    };
    assert_eq!(
        first.carry_out().await.expect("no error"),
        ExitCode::SUCCESS
    );
    assert!(saved_run(&rig, "nightly").completed);

    // The same job the next night: the finished run makes way.
    assert!(name_is_free(&sessions, "nightly").is_ok());
    rig.fake.reply(Reply::new().tool_call(
        "call-1",
        "write_file",
        r#"{"path":"notes.txt","content":"night two\n"}"#,
    ));
    let second = Run {
        ctx: &rig.ctx,
        inline: &inline,
        sessions: &sessions,
        unattended: ON_A_TERMINAL_OR_WITH_YES,
        agent: agent(&rig, &inline, 10, Some("nightly")),
    };
    assert_eq!(
        second.carry_out().await.expect("no error"),
        ExitCode::FAILURE
    );
    let replaced = saved_run(&rig, "nightly");
    assert!(!replaced.completed);
    assert!(
        replaced
            .messages
            .iter()
            .all(|message| !message.text().contains("The first night is done.")),
        "the second run's file holds the second run only"
    );

    // A run that can still be taken up keeps its name.
    let refused = name_is_free(&sessions, "nightly").expect_err("refused");
    let failure = report::failure_of(refused);
    assert_eq!(
        failure.message(),
        "session \"nightly\" holds an agent run that is not finished"
    );
    assert!(
        failure
            .hint()
            .is_some_and(|hint| hint.starts_with("continue it with `gpterminal resume nightly`")),
        "{:?}",
        failure.hint()
    );
}

#[tokio::test]
async fn without_a_terminal_the_run_stops_at_its_first_question() {
    let rig = Rig::new(Capture::plain());
    rig.fake.reply(Reply::new().tool_call(
        "call-1",
        "write_file",
        r#"{"path":"notes.txt","content":"tidy\n"}"#,
    ));
    let inline = Inline::new(&rig.ctx, ON_A_TERMINAL_OR_NOT);
    let sessions = rig.sessions();
    let run = Run {
        ctx: &rig.ctx,
        inline: &inline,
        sessions: &sessions,
        unattended: ON_A_TERMINAL_OR_WITH_YES,
        agent: agent(&rig, &inline, 10, Some("asks")),
    };

    assert_eq!(run.carry_out().await.expect("no error"), ExitCode::FAILURE);
    assert!(!rig.project.path().join("notes.txt").exists());
    assert_eq!(rig.fake.requests().len(), 1, "no step is spent on refusals");
    let err = rig.err();
    assert!(
        err.contains("give `--yes` to approve what the safety policy does not block"),
        "{err}"
    );
    assert!(
        err.contains("continue it with `gpterminal resume asks`"),
        "{err}"
    );
}

#[tokio::test]
async fn a_failed_run_keeps_its_steps_and_is_the_error() {
    let rig = Rig::new(Capture::plain());
    fs::write(rig.project.path().join("notes.txt"), "a\n").expect("write");
    rig.fake
        .reply(Reply::new().tool_call("call-1", "read_file", r#"{"path":"notes.txt"}"#));
    rig.fake.reply(Reply::failure(refused()));
    let inline = Inline::new(&rig.ctx, ON_A_TERMINAL_OR_NOT);
    let sessions = rig.sessions();
    let run = Run {
        ctx: &rig.ctx,
        inline: &inline,
        sessions: &sessions,
        unattended: ON_A_TERMINAL_OR_WITH_YES,
        agent: agent(&rig, &inline, 10, Some("broken")),
    };

    let error = run.carry_out().await.expect_err("the failure");
    assert!(
        error.to_string().contains("the request was refused"),
        "{error}"
    );
    let run = saved_run(&rig, "broken");
    assert_eq!(run.step_count, 2);
    assert!(
        run.messages
            .iter()
            .any(|message| message.tool_call_id.as_deref() == Some("call-1")),
        "the tool round that was done is kept"
    );
}

#[tokio::test]
async fn a_declined_plan_carries_nothing_out_and_saves_nothing() {
    let rig = Rig::new(Capture::with_keys(
        pipe(),
        terminal(),
        [KeyEvent::from(KeyCode::Char('n'))],
    ));
    rig.fake
        .reply(Reply::new().text("1. Read the notes.\n2. Sort them."));
    let inline = Inline::new(&rig.ctx, ON_A_TERMINAL_OR_NOT);
    let sessions = rig.sessions();
    let mut run = Run {
        ctx: &rig.ctx,
        inline: &inline,
        sessions: &sessions,
        unattended: ON_A_TERMINAL_OR_WITH_YES,
        agent: agent(&rig, &inline, 10, Some("planned")),
    };

    let declined = run.plan(false).await.expect("no error");

    assert_eq!(declined, Some(ExitCode::FAILURE));
    assert_eq!(rig.fake.requests().len(), 1);
    assert!(rig.capture.out().contains("2. Sort them."));
    let err = rig.err();
    assert!(err.contains("Carry out this plan?  no"), "{err}");
    assert!(err.contains("nothing was carried out"), "{err}");
    assert!(!rig.sessions().exists("planned").expect("look"));
}

#[tokio::test]
async fn a_plan_approved_with_yes_is_saved_and_then_carried_out() {
    let rig = Rig::new(Capture::plain());
    rig.fake
        .reply(Reply::new().text("1. Read the notes.\n2. Sort them."));
    rig.fake.reply(Reply::new().text("Sorted."));
    let inline = Inline::new(&rig.ctx, ON_A_TERMINAL_OR_NOT);
    let sessions = rig.sessions();
    let mut run = Run {
        ctx: &rig.ctx,
        inline: &inline,
        sessions: &sessions,
        unattended: ON_A_TERMINAL_OR_WITH_YES,
        agent: agent(&rig, &inline, 10, Some("planned")),
    };

    assert_eq!(run.plan(true).await.expect("no error"), None);
    assert!(
        rig.err().contains("Carry out this plan?  yes (`--yes`)"),
        "{}",
        rig.err()
    );
    let saved = saved_run(&rig, "planned");
    assert!(saved.plan_approved);
    assert_eq!(saved.plan.len(), 2);

    assert_eq!(run.carry_out().await.expect("no error"), ExitCode::SUCCESS);
    assert_eq!(rig.asked().last().map(String::as_str), Some(PLAN_APPROVED));
}

#[tokio::test]
async fn resuming_a_finished_run_shows_its_summary_and_asks_no_model() {
    let rig = Rig::new(Capture::plain());
    let mut session = Session::new(
        "done",
        SessionData::Agent(AgentRun {
            objective: "tidy the notes".to_owned(),
            messages: Vec::<Message>::new(),
            cwd: rig.root().display().to_string(),
            auto_approve: false,
            completed: true,
            summary: "The notes are tidy.".to_owned(),
            step_count: 3,
            plan: Vec::new(),
            plan_approved: false,
        }),
    );
    rig.sessions().save(&mut session).expect("save");
    let session = rig.sessions().load("done").expect("load");

    // The rig has no credential: a client would fail to be made.
    let status = resume(&rig.ctx, session).await.expect("no error");

    assert_eq!(status, ExitCode::SUCCESS);
    assert_eq!(rig.capture.out(), "The notes are tidy.\n");
    assert!(
        rig.err()
            .contains("the run saved as done is complete; its summary:"),
        "{}",
        rig.err()
    );
    assert!(rig.fake.requests().is_empty());
}

/// A run saved with `auto_approve`, as `agent --yes` and 3.x's `a` leave
/// it, read back from its file.
#[cfg(unix)]
fn saved_with_auto_approve(rig: &Rig, inline: &Inline) -> Session<Message> {
    let options = AgentOptions {
        max_steps: 10,
        auto_approve: true,
    };
    let mut agent = Agent::start("tidy the build", options, rig.setup(inline.approver()));
    agent.engine_mut().name_session("tidy");
    agent.save(&rig.sessions()).expect("save");
    rig.sessions().load("tidy").expect("load")
}

// The command lines are written for a POSIX shell, and the verdicts
// expected are the ones the policy gives when it reads one.
#[cfg(unix)]
#[tokio::test]
async fn a_resumed_run_started_with_yes_runs_allowed_commands_unasked_and_nothing_more() {
    let rig = Rig::new(Capture::plain());
    fs::create_dir(rig.project.path().join("build")).expect("mkdir");
    let inline = Inline::new(&rig.ctx, ON_A_TERMINAL_OR_NOT);
    let session = saved_with_auto_approve(&rig, &inline);
    rig.fake.reply(Reply::new().tool_call(
        "call-1",
        "run_command",
        r#"{"command":"touch made.txt"}"#,
    ));
    rig.fake.reply(Reply::new().tool_call(
        "call-2",
        "run_command",
        r#"{"command":"rm -rf build"}"#,
    ));
    let setup = rig.setup(resumed_approver(&inline, true));
    let sessions = rig.sessions();
    let run = Run {
        ctx: &rig.ctx,
        inline: &inline,
        sessions: &sessions,
        unattended: ON_A_TERMINAL,
        agent: Agent::resume(session, 10, setup).expect("resumed"),
    };

    // Nobody is at a terminal: the allowed command runs, the one the
    // policy wants confirmed stops the run.
    assert_eq!(run.carry_out().await.expect("no error"), ExitCode::FAILURE);
    assert!(rig.project.path().join("made.txt").exists());
    assert!(rig.project.path().join("build").exists());
    assert_eq!(rig.fake.requests().len(), 2);
    let err = rig.err();
    assert!(
        err.contains("resume it on a terminal to answer what it asks"),
        "{err}"
    );
    assert!(!saved_run(&rig, "tidy").completed);
}

#[cfg(unix)]
#[tokio::test]
async fn a_resumed_run_without_auto_approve_asks_about_an_allowed_command() {
    let rig = Rig::new(Capture::plain());
    let inline = Inline::new(&rig.ctx, ON_A_TERMINAL_OR_NOT);
    let session = saved_with_auto_approve(&rig, &inline);
    rig.fake.reply(Reply::new().tool_call(
        "call-1",
        "run_command",
        r#"{"command":"touch made.txt"}"#,
    ));
    let setup = rig.setup(resumed_approver(&inline, false));
    let sessions = rig.sessions();
    let run = Run {
        ctx: &rig.ctx,
        inline: &inline,
        sessions: &sessions,
        unattended: ON_A_TERMINAL,
        agent: Agent::resume(session, 10, setup).expect("resumed"),
    };

    assert_eq!(run.carry_out().await.expect("no error"), ExitCode::FAILURE);
    assert!(!rig.project.path().join("made.txt").exists());
}
