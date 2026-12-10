use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use gpterminal_core::memory::MemoryStore;
use gpterminal_core::session::{
    Conversation, GptDoRun, Session, SessionData, SessionKind, SessionStore, SessionSummary,
    TranscriptMessage, preview,
};
use gpterminal_core::settings::Overrides;
use gpterminal_core::system::{Clock, SystemInfo, Timestamp};
use gpterminal_core::usage::{UsageNotice, UsageTracker};
use gpterminal_core::{EndpointKind, Failure, MapEnv, Paths, Settings, TokenUsage, UsageSink};
use serde::{Deserialize, Serialize};

/// A stand-in for the message type the AI crate defines, in the JSON 3.x
/// stored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Message {
    role: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    content: String,
}

fn message(role: &str, content: &str) -> Message {
    Message {
        role: role.to_string(),
        content: content.to_string(),
    }
}

fn clock() -> Clock {
    Clock::fixed(Timestamp::parse("2026-12-09T08:30:00Z").unwrap())
}

#[test]
fn a_chat_session_is_created_continued_and_listed() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    let clock = clock();
    let store = SessionStore::new(&paths, clock.clone());

    assert!(
        store
            .open::<Message>("weekly notes", SessionKind::Chat)
            .unwrap()
            .is_none()
    );
    let mut session = Session::new(
        "weekly notes",
        SessionData::Chat(Conversation {
            transcript: vec![TranscriptMessage::new("user", "hello", &clock)],
            history: vec![
                message("system", "You are GPTerminal."),
                message("user", "hello"),
            ],
        }),
    );
    store.save(&mut session).unwrap();
    assert_eq!(session.name, "weekly_notes");

    // The next invocation continues it and adds a turn.
    let mut resumed = store
        .open::<Message>("weekly notes", SessionKind::Chat)
        .unwrap()
        .expect("the session was saved");
    let SessionData::Chat(conversation) = &mut resumed.data else {
        panic!("a chat session was saved");
    };
    assert_eq!(conversation.history[1], message("user", "hello"));
    conversation.transcript.push(TranscriptMessage::new(
        "assistant",
        "Hi.\nHow can I help?",
        &clock,
    ));
    conversation
        .history
        .push(message("assistant", "Hi.\nHow can I help?"));
    store.save(&mut resumed).unwrap();

    // What `sessions` and serve's `sessions_list` show.
    let listing = store.list().unwrap();
    assert_eq!(listing.entries.len(), 1);
    let entry = &listing.entries[0];
    assert_eq!(entry.name, "weekly_notes");
    assert_eq!(entry.kind.as_str(), "chat");
    assert_eq!(
        entry.updated_at.map(Timestamp::rfc3339_seconds).as_deref(),
        Some("2026-12-09T08:30:00Z")
    );
    let SessionSummary::Conversation { messages, last } = &entry.summary else {
        panic!("a chat session has a conversation summary");
    };
    assert_eq!(*messages, 2);
    assert_eq!(
        preview(&last.as_ref().unwrap().content, 90),
        "Hi. How can I help?"
    );
}

#[test]
fn a_refused_session_reaches_the_user_with_its_hint() {
    let dir = tempfile::tempdir().unwrap();
    let store = SessionStore::new(&Paths::at(dir.path()), clock());
    let mut run: Session<Message> = Session::new(
        "deploy",
        SessionData::GptDo(GptDoRun {
            request: "ship it".to_string(),
            messages: vec![message("user", "ship it")],
            cwd: "/repo".to_string(),
            auto_approve: false,
            completed: false,
            summary: String::new(),
        }),
    );
    store.save(&mut run).unwrap();

    let error = store
        .open::<Message>("deploy", SessionKind::Agent)
        .unwrap_err();
    let failure = Failure::from(error);
    assert_eq!(
        failure.message(),
        "session \"deploy\" is a gptdo session, not an agent session"
    );
    assert_eq!(
        failure.hint(),
        Some(
            "use another name, or remove the old session with `gpterminal sessions delete deploy`"
        )
    );
    assert_eq!(failure.exit_code(), 1);
}

#[test]
fn the_tracker_serves_the_ai_client_as_its_usage_sink() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    std::fs::write(paths.config_file(), "cost_limit: 1\nwarn_threshold: 50\n").unwrap();
    let settings = Settings::load(&paths, &MapEnv::new(), &Overrides::default()).unwrap();

    let tracker = Arc::new(UsageTracker::new(&paths, &settings, clock()));
    tracker.set_command("chat");
    let sink: Arc<dyn UsageSink> = tracker.clone();

    assert_eq!(sink.check_budget(), Ok(()));
    sink.record(
        "claude-sonnet-5-5",
        TokenUsage {
            input: 20_000,
            cached_input: 100_000,
            cache_write: 0,
            output: 55_000,
        },
        EndpointKind::Vendor,
    );
    // 0.04 + 0.01 + 0.55.
    let usage = tracker.usage();
    assert!((usage.total_cost - 0.60).abs() < 1e-9);
    assert_eq!(usage.command_usage["chat"].count, 1);
    assert_eq!(
        tracker.take_notices(),
        [UsageNotice::NearLimit {
            percent: usage.total_cost * 100.0,
            spent: usage.total_cost,
            limit: 1.0,
        }]
    );

    sink.record(
        "claude-sonnet-5-5",
        TokenUsage {
            output: 45_000,
            ..TokenUsage::default()
        },
        EndpointKind::Vendor,
    );
    let refusal = sink.check_budget().unwrap_err();
    let failure = Failure::from(refusal);
    assert!(
        failure
            .message()
            .starts_with("monthly cost limit reached ($1.0500 / $1.00)")
    );
}

#[test]
fn a_damaged_usage_file_is_kept_while_dictation_is_charged_by_the_minute() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    std::fs::write(paths.config_file(), "cost_limit: 0.01\n").unwrap();
    let settings = Settings::load(&paths, &MapEnv::new(), &Overrides::default()).unwrap();
    let damaged = "{\"month\": \"2026-12\", \"total_cost\": 5.0, \"calls\":";
    std::fs::write(paths.usage_file(), damaged).unwrap();

    let tracker = UsageTracker::new(&paths, &settings, clock());
    tracker.set_command("s2t");
    // What `s2t` does after a transcription: the sink has no unit for audio.
    tracker.record_audio(
        settings.s2t_model(),
        Duration::from_secs(180),
        settings.s2t_endpoint_kind(),
    );

    let notices = tracker.take_notices();
    let [
        UsageNotice::Unreadable {
            kept_as: Some(kept_as),
            ..
        },
        UsageNotice::NearLimit { .. },
    ] = notices.as_slice()
    else {
        panic!("{notices:?}");
    };
    assert_eq!(std::fs::read_to_string(kept_as).unwrap(), damaged);
    let usage = tracker.usage();
    assert_eq!(usage.command_usage["s2t"].count, 1);
    assert_eq!(usage.audio_seconds, 180.0);
    assert!((usage.total_cost - 0.0135).abs() < 1e-9);
    assert!(tracker.check_budget().is_err());
}

#[test]
fn a_system_prompt_gets_the_machine_and_the_memory() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    let clock = clock();
    let env = MapEnv::new()
        .with("SHELL", "/bin/sh")
        .with("LANG", "en_GB.UTF-8");
    let memory = MemoryStore::new(&paths, clock.clone());
    memory.set("editor", "helix").unwrap();
    memory.set("tests", "run with cargo nextest").unwrap();

    let system = SystemInfo::detect(&paths, &env, &clock, Path::new("/work/project"));
    let prompt = format!(
        "{}\n\n{}",
        system.context_block(),
        memory.load().unwrap().prompt_block().text
    );
    assert!(prompt.starts_with("[System Context]\nOS: "));
    assert!(prompt.contains("\nLocale: en_GB.UTF-8\nWorking directory: /work/project\n\n"));
    assert!(prompt.ends_with(
        "Remembered context from previous conversations:\n- editor: helix\n- tests: run with cargo nextest\n"
    ));

    // The slow facts were cached in the state directory for the next call.
    assert!(paths.system_cache_file().is_file());
    let again = SystemInfo::detect(&paths, &env, &clock, Path::new("/work/project"));
    assert_eq!(again, system);
}
