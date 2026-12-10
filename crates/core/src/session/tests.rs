use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};

use super::*;
use crate::error::Explain;
use crate::paths::Paths;
use crate::system::{Clock, Timestamp};

/// 2026-12-09T08:30:00Z.
const START: i64 = 1_796_805_000;

/// A store whose clock advances one minute per reading.
fn store(dir: &Path) -> SessionStore {
    let seconds = Arc::new(AtomicI64::new(START));
    let clock = Clock::from_fn(move || {
        Timestamp::from_unix_seconds(seconds.fetch_add(60, Ordering::SeqCst)).unwrap()
    });
    SessionStore::new(&Paths::at(dir), clock)
}

fn file(dir: &Path, name: &str) -> PathBuf {
    let sessions = Paths::at(dir).sessions_dir();
    std::fs::create_dir_all(&sessions).unwrap();
    sessions.join(format!("{name}.json"))
}

fn at(text: &str) -> Timestamp {
    Timestamp::parse(text).unwrap()
}

fn chat(name: &str, lines: &[(&str, &str)]) -> Session<Value> {
    Session::new(
        name,
        SessionData::Chat(Conversation {
            transcript: lines
                .iter()
                .map(|(role, content)| TranscriptMessage {
                    role: role.to_string(),
                    content: content.to_string(),
                    timestamp: "11:15".to_string(),
                    created_at: None,
                })
                .collect(),
            history: lines
                .iter()
                .map(|(role, content)| json!({ "role": role, "content": content }))
                .collect(),
        }),
    )
}

fn gptdo(name: &str, completed: bool, summary: &str) -> Session<Value> {
    Session::new(
        name,
        SessionData::GptDo(GptDoRun {
            request: "create a file".to_string(),
            messages: vec![json!({ "role": "user", "content": "create a file" })],
            cwd: "/home/alice/proj".to_string(),
            auto_approve: false,
            completed,
            summary: summary.to_string(),
        }),
    )
}

const CHAT_3X: &str = r#"{
  "kind": "chat",
  "name": "chat-one",
  "updated_at": "2026-07-07T09:15:02.123456Z",
  "chat": {
    "transcript": [
      { "role": "user", "content": "hello", "timestamp": "11:15" },
      { "role": "assistant", "content": "Hi! How can I help?", "timestamp": "11:15" }
    ],
    "history": [
      { "role": "system", "content": "You are GPTerminal, ..." },
      { "role": "user", "content": "hello" },
      { "role": "assistant", "tool_calls": [
          { "id": "call_1", "type": "function", "function": { "name": "list_directory", "arguments": "{\"path\":\".\"}" } } ] },
      { "role": "tool", "content": "a.txt", "tool_call_id": "call_1" },
      { "role": "assistant", "content": "Hi! How can I help?" }
    ]
  }
}"#;

const SERVE_3X: &str = r#"{ "kind": "code", "name": "gui-1", "updated_at": "2026-07-07T09:15:02Z",
  "chat": { "transcript": null, "history": [ { "role": "system", "content": "..." }, { "role": "user", "content": "fix the build" } ] } }"#;

const GPTDO_3X: &str = r#"{
  "kind": "gptdo",
  "name": "do1",
  "updated_at": "2026-07-06T10:00:00Z",
  "gptdo": {
    "request": "create a file",
    "messages": [ { "role": "system", "content": "..." }, { "role": "user", "content": "create a file" } ],
    "cwd": "/home/alice/proj",
    "auto_approve": false,
    "completed": true,
    "summary": "done"
  }
}"#;

const AGENT_3X: &str = r#"{
  "kind": "agent",
  "name": "ag1",
  "updated_at": "2026-07-05T10:00:00Z",
  "agent": {
    "objective": "refactor x",
    "messages": [ { "role": "system", "content": "..." }, { "role": "user", "content": "refactor x" } ],
    "cwd": "/home/alice/proj",
    "auto_approve": true,
    "completed": false,
    "summary": "",
    "step_count": 3
  }
}"#;

#[test]
fn list_rename_delete() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    store
        .save(&mut chat("chat-one", &[("assistant", "hello")]))
        .unwrap();
    store.save(&mut gptdo("plan-one", true, "done")).unwrap();

    let listing = store.list().unwrap();
    let names: Vec<&str> = listing.entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["plan-one", "chat-one"]);
    assert!(listing.unreadable.is_empty());

    store.rename("chat-one", "chat-renamed").unwrap();
    let renamed: Session<Value> = store.load("chat-renamed").unwrap();
    assert_eq!(renamed.name, "chat-renamed");
    assert!(!file(dir.path(), "chat-one").exists());

    store.delete("chat-renamed").unwrap();
    assert!(!file(dir.path(), "chat-renamed").exists());
}

#[test]
fn delete_removes_durable_state() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    store.save(&mut gptdo("abort-me", false, "")).unwrap();
    assert!(store.load::<Value>("abort-me").is_ok());
    assert!(store.exists("abort-me").unwrap());

    store.delete("abort-me").unwrap();
    assert!(!store.exists("abort-me").unwrap());
    let error = store.load::<Value>("abort-me").unwrap_err();
    assert_eq!(error.to_string(), "session \"abort-me\" not found");
    assert!(matches!(
        store.delete("abort-me"),
        Err(SessionError::NotFound { .. })
    ));
}

#[test]
fn a_new_session_is_written_in_the_3x_layout() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let mut session = chat("chat one!", &[("user", "hello")]);
    store.save(&mut session).unwrap();
    assert_eq!(session.name, "chat_one");
    assert_eq!(session.updated_at, Some(at("2026-12-09T08:30:00Z")));
    assert_eq!(session.created_at, session.updated_at);

    let text = std::fs::read_to_string(file(dir.path(), "chat_one")).unwrap();
    assert_eq!(
        text,
        r#"{
  "kind": "chat",
  "name": "chat_one",
  "updated_at": "2026-12-09T08:30:00Z",
  "schema_version": 1,
  "created_at": "2026-12-09T08:30:00Z",
  "requested_name": "chat one!",
  "chat": {
    "transcript": [
      {
        "role": "user",
        "content": "hello",
        "timestamp": "11:15"
      }
    ],
    "history": [
      {
        "content": "hello",
        "role": "user"
      }
    ]
  }
}"#
    );
}

#[test]
fn every_3x_kind_loads_and_survives_a_save() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    for (name, text) in [
        ("chat-one", CHAT_3X),
        ("gui-1", SERVE_3X),
        ("do1", GPTDO_3X),
        ("ag1", AGENT_3X),
    ] {
        std::fs::write(file(dir.path(), name), text).unwrap();
        let mut loaded: Session<Value> = store.load(name).unwrap();
        assert_eq!(loaded.created_at, None);
        assert_eq!(loaded.requested_name, None);
        let before = loaded.clone();

        store.save(&mut loaded).unwrap();
        let reloaded: Session<Value> = store.load(name).unwrap();
        assert_eq!(reloaded.data, before.data, "{name}");
        // A 3.x file has no creation time, and saving does not invent one.
        assert_eq!(reloaded.created_at, None);
        assert!(reloaded.updated_at > before.updated_at);

        // What 3.x reads back: its own top-level fields, still in place.
        let written: Value =
            serde_json::from_slice(&std::fs::read(file(dir.path(), name)).unwrap()).unwrap();
        let original: Value = serde_json::from_str(text).unwrap();
        assert_eq!(written["kind"], original["kind"]);
        assert_eq!(written["name"], original["name"]);
        assert_eq!(written["schema_version"], 1);
        for payload in ["gptdo", "agent"] {
            assert_eq!(written[payload], original[payload], "{name}");
        }
        assert_eq!(written["chat"]["history"], original["chat"]["history"]);
    }

    let chat: Session<Value> = store.load("chat-one").unwrap();
    let SessionData::Chat(conversation) = &chat.data else {
        panic!("chat-one is a chat session");
    };
    assert_eq!(conversation.transcript.len(), 2);
    assert_eq!(conversation.transcript[1].timestamp, "11:15");
    assert_eq!(conversation.history.len(), 5);
    assert_eq!(conversation.history[2]["tool_calls"][0]["id"], "call_1");

    // Serve mode wrote `"transcript": null`.
    let served: Session<Value> = store.load("gui-1").unwrap();
    let SessionData::Code(conversation) = &served.data else {
        panic!("gui-1 is a code session");
    };
    assert!(conversation.transcript.is_empty());
    assert_eq!(conversation.history.len(), 2);

    let agent: Session<Value> = store.load("ag1").unwrap();
    let SessionData::Agent(run) = &agent.data else {
        panic!("ag1 is an agent session");
    };
    assert_eq!(run.step_count, 3);
    assert!(run.auto_approve && !run.completed);
    assert!(run.plan.is_empty() && !run.plan_approved);
}

#[test]
fn odd_but_legal_3x_records_load() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    // No updated_at, null arrays, a chat record without its chat object,
    // nine fractional digits, unknown fields.
    std::fs::write(
        file(dir.path(), "bare"),
        r#"{"kind":"chat","name":"bare","future_field":{"x":1}}"#,
    )
    .unwrap();
    std::fs::write(
        file(dir.path(), "nulls"),
        r#"{"kind":"gptdo","name":"nulls","updated_at":"2026-12-09T08:30:16.123456789Z","gptdo":{"request":"r","messages":null,"cwd":"","auto_approve":false,"completed":false,"summary":""}}"#,
    )
    .unwrap();
    std::fs::write(
        file(dir.path(), "planned"),
        r#"{"kind":"agent","name":"planned","updated_at":"not a time","agent":{"objective":"o","messages":[],"cwd":"","auto_approve":false,"completed":false,"summary":"","step_count":1,"plan":[{"title":"read","status":"done"},{"title":"write","detail":"carefully","status":"someday"},{"title":"test"}],"plan_approved":true}}"#,
    )
    .unwrap();

    let bare: Session<Value> = store.load("bare").unwrap();
    assert_eq!(bare.updated_at, None);
    assert_eq!(bare.data, SessionData::Chat(Conversation::default()));

    let nulls: Session<Value> = store.load("nulls").unwrap();
    assert_eq!(nulls.updated_at, Some(at("2026-12-09T08:30:16.123456789Z")));
    assert!(matches!(&nulls.data, SessionData::GptDo(run) if run.messages.is_empty()));

    let planned: Session<Value> = store.load("planned").unwrap();
    assert_eq!(planned.updated_at, None);
    let SessionData::Agent(run) = &planned.data else {
        panic!("planned is an agent session");
    };
    let statuses: Vec<PlanStatus> = run.plan.iter().map(|step| step.status).collect();
    assert_eq!(
        statuses,
        [PlanStatus::Done, PlanStatus::Pending, PlanStatus::Pending]
    );
    assert_eq!(run.plan[1].detail, "carefully");
    assert!(run.plan_approved);

    // The plan is written back in the 3.x field shapes.
    let mut planned = planned;
    store.save(&mut planned).unwrap();
    let written: Value =
        serde_json::from_slice(&std::fs::read(file(dir.path(), "planned")).unwrap()).unwrap();
    assert_eq!(
        written["agent"]["plan"],
        json!([
            { "title": "read", "status": "done" },
            { "title": "write", "detail": "carefully", "status": "pending" },
            { "title": "test", "status": "pending" }
        ])
    );
    assert_eq!(written["agent"]["plan_approved"], true);
}

#[test]
fn a_session_of_another_kind_is_never_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    store.save(&mut gptdo("build", false, "")).unwrap();
    let before = std::fs::read(file(dir.path(), "build")).unwrap();

    // 3.x: `chat --session build` ignored the gptdo record, then replaced it.
    let error = store.open::<Value>("build", SessionKind::Chat).unwrap_err();
    assert_eq!(
        error.to_string(),
        "session \"build\" is a gptdo session, not a chat session"
    );
    assert!(
        error
            .hint()
            .unwrap()
            .contains("gpterminal sessions delete build")
    );

    let error = store
        .save(&mut chat("build", &[("user", "hi")]))
        .unwrap_err();
    assert!(matches!(
        error,
        SessionError::KindMismatch {
            existing: SessionKind::GptDo,
            requested: SessionKind::Chat,
            ..
        }
    ));
    assert_eq!(std::fs::read(file(dir.path(), "build")).unwrap(), before);

    // The code UI loaded any record with a chat object and saved it as code.
    store.save(&mut chat("talk", &[("user", "hi")])).unwrap();
    let error = store.open::<Value>("talk", SessionKind::Code).unwrap_err();
    assert_eq!(
        error.to_string(),
        "session \"talk\" is a chat session, not a code session"
    );
    let error = store
        .open::<Value>("build", SessionKind::Agent)
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "session \"build\" is a gptdo session, not an agent session"
    );
}

#[test]
fn opening_distinguishes_new_from_existing() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    assert_eq!(
        store.open::<Value>("fresh", SessionKind::Chat).unwrap(),
        None
    );

    store.save(&mut chat("fresh", &[("user", "hi")])).unwrap();
    let opened = store
        .open::<Value>("fresh", SessionKind::Chat)
        .unwrap()
        .unwrap();
    assert_eq!(opened.kind(), SessionKind::Chat);
    assert_eq!(opened.name, "fresh");
}

#[test]
fn two_names_that_map_to_one_file_do_not_share_a_session() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    store
        .save(&mut chat("proj A", &[("user", "first")]))
        .unwrap();

    // The same name again, and the stored name itself, reach the session.
    assert!(
        store
            .open::<Value>("proj A", SessionKind::Chat)
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .open::<Value>(" proj_A ", SessionKind::Chat)
            .unwrap()
            .is_some()
    );

    // 3.x silently continued (and overwrote) `proj A` here.
    let error = store
        .open::<Value>("proj/A", SessionKind::Chat)
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "\"proj/A\" would be stored as \"proj_A\", which already holds the session \"proj A\""
    );
    assert!(matches!(
        store.save(&mut chat("proj/A", &[("user", "second")])),
        Err(SessionError::NameCollision { .. })
    ));
    let kept: Session<Value> = store.load("proj_A").unwrap();
    assert!(matches!(&kept.data, SessionData::Chat(c) if c.transcript[0].content == "first"));

    assert_eq!(
        error.hint().as_deref(),
        Some("use `proj_A` to reach that session, or choose another name")
    );

    // A session loaded and saved again is not a collision with itself.
    let mut kept = kept;
    store.save(&mut kept).unwrap();
}

#[test]
fn a_3x_session_takes_the_first_other_name_it_is_opened_by() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    std::fs::write(file(dir.path(), "old_one"), CHAT_3X).unwrap();

    // 3.x recorded no name. The stored name claims nothing, however often
    // it is used.
    let mut canonical = store
        .open::<Value>("old_one", SessionKind::Chat)
        .unwrap()
        .unwrap();
    assert_eq!(canonical.requested_name, None);
    store.save(&mut canonical).unwrap();
    let on_disk: Value =
        serde_json::from_slice(&std::fs::read(file(dir.path(), "old_one")).unwrap()).unwrap();
    assert_eq!(on_disk.get("requested_name"), None);

    // The first other spelling becomes the session's name with its save.
    let mut claimed = store
        .open::<Value>("old one", SessionKind::Chat)
        .unwrap()
        .unwrap();
    assert_eq!(claimed.requested_name.as_deref(), Some("old one"));
    store.save(&mut claimed).unwrap();

    // Without the claim, the refusal below would never apply to a session
    // from 3.x: `old/one` would open it, and a new session of that name
    // replace it.
    let error = store
        .open::<Value>("old/one", SessionKind::Chat)
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "\"old/one\" would be stored as \"old_one\", which already holds the session \"old one\""
    );
    assert!(matches!(
        store.save(&mut chat("old/one", &[("user", "new")])),
        Err(SessionError::NameCollision { .. })
    ));
    let kept: Session<Value> = store.load("old_one").unwrap();
    assert!(matches!(&kept.data, SessionData::Chat(c) if c.transcript[0].content == "hello"));
    for name in ["old one", "old_one"] {
        assert!(
            store
                .open::<Value>(name, SessionKind::Chat)
                .unwrap()
                .is_some()
        );
    }
}

#[test]
fn a_new_session_replaces_a_3x_file_nobody_has_named() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    std::fs::write(file(dir.path(), "old_one"), CHAT_3X).unwrap();
    // As in 3.x: whether `old one` is the name this file was created under
    // cannot be known. The next save records it.
    store
        .save(&mut chat("old one", &[("user", "new")]))
        .unwrap();
    assert!(matches!(
        store.save(&mut chat("old/one", &[("user", "newer")])),
        Err(SessionError::NameCollision { .. })
    ));
}

#[test]
fn the_file_name_is_the_identity_not_the_name_inside() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    store.save(&mut chat("a", &[("user", "hi")])).unwrap();
    std::fs::copy(file(dir.path(), "a"), file(dir.path(), "b")).unwrap();
    std::fs::write(
        file(dir.path(), "odd"),
        r#"{"kind":"chat","name":"../../evil","updated_at":"2026-01-01T00:00:00Z","chat":{"transcript":[],"history":[]}}"#,
    )
    .unwrap();

    // 3.x listed `a` twice and an `evil` that could not be opened.
    let listing = store.list().unwrap();
    let mut names: Vec<&str> = listing.entries.iter().map(|e| e.name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, ["a", "b", "odd"]);

    let mut odd: Session<Value> = store.load("odd").unwrap();
    assert_eq!(odd.name, "odd");
    store.save(&mut odd).unwrap();
    let written: Value =
        serde_json::from_slice(&std::fs::read(file(dir.path(), "odd")).unwrap()).unwrap();
    assert_eq!(written["name"], "odd");
}

#[test]
fn unreadable_files_are_reported_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    store.save(&mut chat("good", &[("user", "hi")])).unwrap();
    let broken = b"{ \"kind\": \"chat\", b";
    std::fs::write(file(dir.path(), "broken"), broken).unwrap();
    std::fs::write(
        file(dir.path(), "strange"),
        r#"{"kind":"video","name":"strange"}"#,
    )
    .unwrap();
    std::fs::write(
        file(dir.path(), "half"),
        r#"{"kind":"agent","name":"half"}"#,
    )
    .unwrap();
    std::fs::write(file(dir.path(), "my chat"), CHAT_3X).unwrap();
    std::fs::write(
        file(dir.path(), "notes").with_extension("txt"),
        "not a session",
    )
    .unwrap();
    std::fs::create_dir(file(dir.path(), "folder")).unwrap();

    let listing = store.list().unwrap();
    assert_eq!(listing.entries.len(), 1);
    assert_eq!(listing.entries[0].name, "good");
    let unreadable: Vec<(&str, &str)> = listing
        .unreadable
        .iter()
        .map(|u| (u.file_name.as_str(), u.reason.as_str()))
        .collect();
    assert_eq!(unreadable.len(), 4, "{unreadable:?}");
    assert_eq!(unreadable[0].0, "broken.json");
    assert_eq!(unreadable[1].0, "half.json");
    assert!(
        unreadable[1]
            .1
            .starts_with("the agent session has no `agent` data")
    );
    assert_eq!(
        unreadable[2],
        ("my chat.json", "the file name is not a valid session name")
    );
    assert_eq!(unreadable[3].0, "strange.json");
    assert!(
        unreadable[3]
            .1
            .starts_with("unsupported session kind \"video\"")
    );

    let error = store.load::<Value>("broken").unwrap_err();
    assert!(matches!(error, SessionError::Corrupt { .. }));
    let message = error.to_string();
    assert!(
        message.starts_with("session \"broken\" cannot be read: "),
        "{message}"
    );
    // Serve mode forwards this text to GUI clients.
    assert!(!message.contains(&dir.path().to_string_lossy().into_owned()));

    assert!(matches!(
        store.save(&mut chat("broken", &[("user", "hi")])),
        Err(SessionError::Corrupt { .. })
    ));
    // 3.x renamed the corrupt file first and reported the error afterwards.
    assert!(matches!(
        store.rename("broken", "mended"),
        Err(SessionError::Corrupt { .. })
    ));
    assert_eq!(std::fs::read(file(dir.path(), "broken")).unwrap(), broken);
    assert!(!file(dir.path(), "mended").exists());
    assert!(matches!(
        store.export_markdown("strange"),
        Err(SessionError::Corrupt { .. })
    ));
}

#[test]
fn listing_reads_summaries_newest_first() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    assert_eq!(store.list().unwrap(), SessionListing::default());

    std::fs::write(
        file(dir.path(), "undated"),
        r#"{"kind":"chat","name":"undated"}"#,
    )
    .unwrap();
    std::fs::write(file(dir.path(), "ag1"), AGENT_3X).unwrap();
    std::fs::write(file(dir.path(), "do1"), GPTDO_3X).unwrap();
    std::fs::write(file(dir.path(), "chat-one"), CHAT_3X).unwrap();

    let listing = store.list().unwrap();
    let names: Vec<&str> = listing.entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["chat-one", "do1", "ag1", "undated"]);

    assert_eq!(listing.entries[0].kind, SessionKind::Chat);
    assert_eq!(
        listing.entries[0].updated_at,
        Some(at("2026-07-07T09:15:02.123456Z"))
    );
    assert_eq!(
        listing.entries[0].summary,
        SessionSummary::Conversation {
            messages: 2,
            last: Some(TranscriptMessage {
                role: "assistant".to_string(),
                content: "Hi! How can I help?".to_string(),
                timestamp: "11:15".to_string(),
                created_at: None,
            }),
        }
    );
    assert_eq!(
        listing.entries[1].summary,
        SessionSummary::GptDo {
            request: "create a file".to_string(),
            cwd: "/home/alice/proj".to_string(),
            auto_approve: false,
            completed: true,
            summary: "done".to_string(),
            messages: 2,
        }
    );
    // 3.x showed nothing at all for agent sessions.
    assert_eq!(
        listing.entries[2].summary,
        SessionSummary::Agent {
            objective: "refactor x".to_string(),
            cwd: "/home/alice/proj".to_string(),
            auto_approve: true,
            completed: false,
            summary: String::new(),
            step_count: 3,
            messages: 2,
        }
    );
    assert_eq!(
        listing.entries[3].summary,
        SessionSummary::Conversation {
            messages: 0,
            last: None
        }
    );
}

#[test]
fn renaming_keeps_the_timestamp_and_never_replaces_a_session() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    store.save(&mut chat("first", &[("user", "one")])).unwrap();
    store.save(&mut chat("second", &[("user", "two")])).unwrap();
    let first: Session<Value> = store.load("first").unwrap();

    let error = store.rename("first", "second").unwrap_err();
    assert_eq!(error.to_string(), "session \"second\" already exists");
    let second: Session<Value> = store.load("second").unwrap();
    assert!(matches!(&second.data, SessionData::Chat(c) if c.transcript[0].content == "two"));

    assert!(matches!(
        store.rename("missing", "anything"),
        Err(SessionError::NotFound { .. })
    ));
    // Renaming to the same name is nothing to do for a session that
    // exists, and still an error for one that does not.
    store.rename("first", " first ").unwrap();
    assert!(matches!(
        store.rename("nope", "nope"),
        Err(SessionError::NotFound { .. })
    ));

    store.rename("first", "my first!").unwrap();
    let renamed: Session<Value> = store.load("my_first").unwrap();
    assert_eq!(renamed.name, "my_first");
    assert_eq!(renamed.requested_name.as_deref(), Some("my first!"));
    assert_eq!(renamed.data, first.data);
    // 3.x stamped the rename time and the session jumped to the top.
    assert_eq!(renamed.updated_at, first.updated_at);
    assert_eq!(renamed.created_at, first.created_at);
    assert_eq!(store.list().unwrap().entries[0].name, "second");
    assert!(!file(dir.path(), "first").exists());
    let leftovers: Vec<_> = std::fs::read_dir(Paths::at(dir.path()).sessions_dir())
        .unwrap()
        .map(|item| item.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| !name.ends_with(".json"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[test]
fn renaming_changes_the_two_names_and_not_another_byte() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    // Members and numbers this build has no type for. Read into the
    // session type and written back, the three unknown members would be
    // gone and the numbers would read 1.2345678901234568e+22 and 1.0.
    let original = r#"{
  "kind": "chat",
  "name": "a",
  "updated_at": "2026-07-07T09:15:02.123456Z",
  "added_by_a_later_version": { "keep": [1, 2, 3] },
  "chat": {
    "zebra_first": true,
    "transcript": [ { "role": "user", "content": "hi \u003c there", "timestamp": "11:15", "seen": false } ],
    "history": [ { "role": "user", "content": "hi", "big": 12345678901234567890123, "fine": 1.0000000000000000001 } ]
  }
}"#;
    std::fs::write(file(dir.path(), "a"), original).unwrap();

    store.rename("a", "my b!").unwrap();
    assert_eq!(
        store.read_raw("my_b").unwrap(),
        original
            .replace(r#""name": "a""#, r#""name": "my_b""#)
            .replace(
                "{\n  \"kind\"",
                "{\n  \"requested_name\": \"my b!\",\n  \"kind\""
            )
    );
    assert!(!file(dir.path(), "a").exists());

    // Renamed again, the name it now records is replaced where it stands.
    store.rename("my_b", "c").unwrap();
    assert_eq!(
        store.read_raw("c").unwrap(),
        original
            .replace(r#""name": "a""#, r#""name": "c""#)
            .replace(
                "{\n  \"kind\"",
                "{\n  \"requested_name\": \"c\",\n  \"kind\""
            )
    );
    let renamed: Session<Value> = store.load("c").unwrap();
    assert_eq!(renamed.updated_at, Some(at("2026-07-07T09:15:02.123456Z")));
}

#[test]
fn a_file_that_does_not_load_is_not_renamed() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let broken = r#"{"kind":"chat","name":"a","chat":{"transcript":"#;
    std::fs::write(file(dir.path(), "a"), broken).unwrap();
    for new in ["b", "a"] {
        assert!(matches!(
            store.rename("a", new),
            Err(SessionError::Corrupt { .. })
        ));
    }
    assert_eq!(
        std::fs::read_to_string(file(dir.path(), "a")).unwrap(),
        broken
    );
    assert!(!file(dir.path(), "b").exists());
}

#[test]
fn renaming_to_another_letter_case_works_on_every_file_system() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    store.save(&mut chat("foo", &[("user", "hi")])).unwrap();
    // 3.x answered `session "Foo" already exists` where names ignore case.
    store.rename("foo", "Foo").unwrap();
    let renamed: Session<Value> = store.load("Foo").unwrap();
    assert_eq!(renamed.name, "Foo");
    let on_disk: Vec<String> = std::fs::read_dir(Paths::at(dir.path()).sessions_dir())
        .unwrap()
        .map(|item| item.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(on_disk, ["Foo.json"]);
}

#[test]
fn stale_temporary_files_are_swept_and_fresh_ones_kept() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = Paths::at(dir.path()).sessions_dir();
    std::fs::create_dir_all(&sessions).unwrap();
    for name in [".session-123.tmp", ".tmp-abc"] {
        std::fs::write(sessions.join(name), b"{").unwrap();
    }
    let now = Timestamp::from_system_time(SystemTime::now()).unwrap();

    let soon = SessionStore::new(&Paths::at(dir.path()), Clock::fixed(now));
    assert_eq!(soon.list().unwrap(), SessionListing::default());
    assert!(sessions.join(".session-123.tmp").exists());
    assert!(sessions.join(".tmp-abc").exists());

    let later = now.plus(Duration::from_secs(2 * 60 * 60));
    let much_later = SessionStore::new(&Paths::at(dir.path()), Clock::fixed(later));
    assert_eq!(much_later.list().unwrap(), SessionListing::default());
    assert!(!sessions.join(".session-123.tmp").exists());
    assert!(!sessions.join(".tmp-abc").exists());
}

#[test]
fn previews_are_cut_between_characters_by_the_columns_they_fill() {
    assert_eq!(preview("  short\nline  ", 90), "short line");
    // 3.x cut at byte 90, in the middle of a character.
    let text = "é".repeat(100);
    assert_eq!(preview(&text, 90), format!("{}...", "é".repeat(90)));
    assert_eq!(preview("exact", 5), "exact");
    assert_eq!(preview("", 10), "");

    // A CJK character fills two columns: 90 of them were 180 wide.
    let wide = "語".repeat(120);
    assert_eq!(preview(&wide, 90), format!("{}...", "語".repeat(45)));
    assert_eq!(preview("日本語のテキスト", 6), "日本語...");
    assert_eq!(preview("日本語のテキスト", 7), "日本語...");
    assert_eq!(preview("日本語", 6), "日本語");
    assert_eq!(preview("日本語", 1), "...");
}

#[test]
fn previews_never_split_what_the_terminal_draws_as_one() {
    // A combining accent stays with its letter.
    assert_eq!(preview("cafe\u{301} au lait", 4), "cafe\u{301}...");
    assert_eq!(preview("cafe\u{301} au lait", 3), "caf...");
    // An emoji with its variation selector, and a family joined by U+200D.
    assert_eq!(preview("a\u{2764}\u{fe0f}bc", 2), "a\u{2764}\u{fe0f}...");
    let family = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}";
    assert_eq!(preview(&format!("ab{family}cd"), 4), "ab...");
    assert_eq!(
        preview(&format!("ab{family}cd"), 8),
        format!("ab{family}...")
    );
    assert_eq!(
        preview(&format!("ab{family}cd"), 10),
        format!("ab{family}cd")
    );
}

#[test]
fn previews_carry_no_control_characters() {
    assert_eq!(preview("safe\rEVIL", 90), "safe EVIL");
    assert_eq!(
        preview("clear\u{1b}[2J\u{1b}]0;title\u{7}x", 90),
        "clear [2J ]0;title x"
    );
    assert_eq!(
        preview("a\0b\tc\u{b}d\u{c}e\u{2028}f\u{85}g", 90),
        "a b c d e f g"
    );
    assert_eq!(preview("\u{1b}[31m", 90), "[31m");
}

#[test]
fn the_raw_export_is_the_file_itself() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let text = r#"{"kind":"chat","name":"raw","unknown_to_this_version":[1,2,3],"chat":{"transcript":null,"history":null}}"#;
    std::fs::write(file(dir.path(), "raw"), text).unwrap();
    // 3.x re-serialised the record and called the result "raw".
    assert_eq!(store.read_raw("raw").unwrap(), text);
    assert!(matches!(
        store.read_raw("absent"),
        Err(SessionError::NotFound { .. })
    ));
}

#[test]
fn a_chat_exports_in_the_3x_markdown_layout() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    std::fs::write(file(dir.path(), "chat-one"), CHAT_3X).unwrap();
    assert_eq!(
        store.export_markdown("chat-one").unwrap(),
        "# Chat Session: chat-one\n\n**Date:** Tue, 07 Jul 2026 09:15:02 UTC\n\n---\n\n### user \u{2014} 11:15\n\nhello\n\n### assistant \u{2014} 11:15\n\nHi! How can I help?\n\n"
    );

    std::fs::write(file(dir.path(), "gui-1"), SERVE_3X).unwrap();
    assert_eq!(
        store.export_markdown("gui-1").unwrap(),
        "# Code Session: gui-1\n\n**Date:** Tue, 07 Jul 2026 09:15:02 UTC\n\n---\n\n"
    );
}

#[test]
fn transcript_entries_carry_a_full_timestamp_from_4_0_on() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Clock::fixed(at("2026-12-09T23:30:00Z")).with_utc_offset(2);
    let store = SessionStore::new(&Paths::at(dir.path()), clock.clone());
    let entry = TranscriptMessage::new("user", "late question", &clock);
    assert_eq!(entry.timestamp, "01:30");
    assert_eq!(entry.created_at, Some(at("2026-12-09T23:30:00Z")));

    let mut session: Session<Value> = Session::new(
        "night",
        SessionData::Code(Conversation {
            transcript: vec![
                entry,
                TranscriptMessage {
                    role: "system".to_string(),
                    content: "hidden".to_string(),
                    timestamp: String::new(),
                    created_at: None,
                },
                TranscriptMessage {
                    role: "assistant".to_string(),
                    content: "undated answer".to_string(),
                    timestamp: String::new(),
                    created_at: None,
                },
            ],
            history: Vec::new(),
        }),
    );
    store.save(&mut session).unwrap();
    let text = std::fs::read_to_string(file(dir.path(), "night")).unwrap();
    assert!(text.contains("\"timestamp\": \"01:30\""));
    assert!(text.contains("\"created_at\": \"2026-12-09T23:30:00Z\""));

    // 3.x could only print a time of day.
    assert_eq!(
        store.export_markdown("night").unwrap(),
        "# Code Session: night\n\n**Date:** Thu, 10 Dec 2026 01:30:00 +02\n\n---\n\n### user \u{2014} 2026-12-10 01:30\n\nlate question\n\n### assistant\n\nundated answer\n\n"
    );
}

#[test]
fn a_gptdo_run_exports_in_the_3x_markdown_layout() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    std::fs::write(file(dir.path(), "do1"), GPTDO_3X).unwrap();
    assert_eq!(
        store.export_markdown("do1").unwrap(),
        "# GPTDo Session: do1\n\n**Date:** Mon, 06 Jul 2026 10:00:00 UTC\n\n**Request:** create a file\n\n**Working Directory:** /home/alice/proj\n\n**Status:** completed\n\n---\n\n### user\n\ncreate a file\n\n---\n\n**Summary:** done\n"
    );
}

#[test]
fn an_agent_export_shows_tool_calls_and_fences_tool_output() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let long_output = format!("{}\n```\nfenced inside\n```", "x".repeat(3_000));
    let mut session: Session<Value> = Session::new(
        "ag2",
        SessionData::Agent(AgentRun {
            objective: "tidy up".to_string(),
            messages: vec![
                json!({ "role": "system", "content": "You are an agent." }),
                json!({ "role": "user", "content": [
                    { "type": "text", "text": "tidy up" },
                    { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAAA" } }
                ] }),
                // 3.x left this turn out: it has no content.
                json!({ "role": "assistant", "tool_calls": [
                    { "id": "call_1", "type": "function",
                      "function": { "name": "run_command", "arguments": "{\"command\":\"ls\"}" } },
                    { "id": "call_2", "type": "function",
                      "function": { "name": "read_file", "arguments": format!("{{\"path\":\"{}\"}}", "p".repeat(300)) } }
                ] }),
                json!({ "role": "tool", "content": "a.txt\nb.txt\n", "tool_call_id": "call_1" }),
                json!({ "role": "tool", "content": long_output, "name": "read_file", "tool_call_id": "call_2" }),
                json!({ "role": "assistant", "content": "All tidy." }),
                json!({ "role": "assistant" }),
            ],
            cwd: "/work".to_string(),
            auto_approve: false,
            completed: true,
            summary: "tidied".to_string(),
            step_count: 2,
            plan: Vec::new(),
            plan_approved: false,
        }),
    );
    store.save(&mut session).unwrap();
    let markdown = store.export_markdown("ag2").unwrap();

    assert!(markdown.starts_with(
        "# Agent Session: ag2\n\n**Date:** Wed, 09 Dec 2026 08:30:00 UTC\n\n**Objective:** tidy up\n\n**Working Directory:** /work\n\n**Status:** completed\n\n**Steps:** 2\n\n---\n\n### user\n\ntidy up\n[image]\n\n"
    ));
    assert!(!markdown.contains("You are an agent."));
    assert!(markdown.contains(
        "### assistant\n\n- called `run_command` with `{\"command\":\"ls\"}`\n- called `read_file` with `{\"path\":\""
    ));
    assert!(markdown.contains(&format!("{}...`\n\n", "p".repeat(191))));
    assert!(markdown.contains("### tool \u{2014} run_command\n\n```\na.txt\nb.txt\n```\n\n"));
    // Long output is cut, and its own fences cannot end the block.
    assert!(markdown.contains("### tool \u{2014} read_file\n\n````\nxxxx"));
    assert!(markdown.contains("characters omitted ...]\n"));
    assert!(markdown.contains("\nfenced inside\n```\n````\n\n"));
    assert!(!markdown.contains(&"x".repeat(2_001)));
    assert!(markdown.ends_with("### assistant\n\nAll tidy.\n\n---\n\n**Summary:** tidied\n"));
}

#[test]
fn the_openclaw_session_key_travels_with_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let mut session = chat("remote", &[("user", "hi")]);
    session.openclaw_session_key = Some("gpterminal-1765271640123".to_string());
    store.save(&mut session).unwrap();
    let loaded: Session<Value> = store.load("remote").unwrap();
    assert_eq!(
        loaded.openclaw_session_key.as_deref(),
        Some("gpterminal-1765271640123")
    );
    assert_eq!(loaded, session);
}

#[cfg(unix)]
#[test]
fn session_files_are_readable_by_their_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let store = store(&state);
    store
        .save(&mut chat("private", &[("user", "secret")]))
        .unwrap();
    store.rename("private", "moved").unwrap();
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&file(&state, "moved")), 0o600);
    assert_eq!(mode(&Paths::at(&state).sessions_dir()), 0o700);
}
