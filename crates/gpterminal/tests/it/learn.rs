//! `learn` without a terminal: the lesson as a document, the saved lessons,
//! and what is refused. The practice loop needs a terminal and is tested in
//! the crate, with a scripted learner.

use serde_json::{Value, json};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::support::{Finished, Sandbox, finish};

const KEY: &str = "sk-test-0123456789abcdefghij";
/// A topic of one word that is no program anywhere: what the machine has to
/// say about it is the same on every machine.
const TOPIC: &str = "zzqx-notacommand";

fn lesson() -> Value {
    json!({
        "title": "Meet zzqx",
        "summary": "What zzqx is and how to get it.",
        "steps": [
            {
                "title": "Install it",
                "explain": "`zzqx` is **not installed** here.",
                "example": {"command": "zzqx --version", "explain": "prints the version"},
                "exercise": null
            },
            {
                "title": "Make a file",
                "explain": "Files hold data.",
                "example": null,
                "exercise": {
                    "task": "Create notes.txt.",
                    "setup": [],
                    "check": {"type": "file_exists", "path": "notes.txt"},
                    "hints": ["touch"],
                    "solution": "touch notes.txt",
                    "interactive": false
                }
            },
            {"title": "Broken", "explain": "", "exercise": null}
        ],
        "recap": "- `touch` creates a file"
    })
}

const DOCUMENT: &str = "# Meet zzqx\n\
    \n\
    What zzqx is and how to get it.\n\
    \n\
    ## 1. Install it\n\
    \n\
    `zzqx` is **not installed** here.\n\
    \n\
    ```sh\nzzqx --version\n```\n\
    \n\
    prints the version\n\
    \n\
    ## 2. Make a file\n\
    \n\
    Files hold data.\n\
    \n\
    **Try it:** Create notes.txt.\n\
    \n\
    **Solution:**\n\
    \n\
    ```sh\ntouch notes.txt\n```\n\
    \n\
    ## Recap\n\
    \n\
    - `touch` creates a file\n";

/// A chat endpoint that answers every request with `reply`, `calls` times.
async fn provider(reply: &str, calls: u64) -> MockServer {
    let server = MockServer::start().await;
    let chunk = json!({
        "choices": [{"index": 0, "delta": {"content": reply}, "finish_reason": "stop"}]
    });
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("authorization", format!("Bearer {KEY}")))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!("data: {chunk}\n\ndata: [DONE]\n\n"),
            "text/event-stream",
        ))
        .expect(calls)
        .mount(&server)
        .await;
    server
}

async fn learn(sandbox: &Sandbox, server: &MockServer, args: &[&str]) -> Finished {
    let mut command = sandbox.run(&[&["learn"], args].concat());
    command
        .env("OPENAI_API_BASE_URL", format!("{}/v1", server.uri()))
        .env("OPENAI_API_KEY", KEY);
    tokio::task::spawn_blocking(move || finish(&mut command))
        .await
        .expect("the run does not panic")
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_terminal_the_lesson_is_printed_as_markdown_and_saved() {
    let server = provider(&lesson().to_string(), 1).await;
    let sandbox = Sandbox::new();

    let run = learn(
        &sandbox,
        &server,
        &[TOPIC, "--level", "advanced", "--steps", "3"],
    )
    .await;
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(run.stdout, DOCUMENT);
    let said: Vec<&str> = run.stderr.lines().collect();
    assert_eq!(said.len(), 2, "{}", run.stderr);
    assert!(
        said[0].starts_with(&format!("{TOPIC} is not installed - ")),
        "{}",
        said[0]
    );
    assert_eq!(
        said[1],
        "- 1 step the model wrote could not be used and is left out"
    );

    // What was sent: the topic as data, the machine's facts and the
    // learner's choices as instructions.
    let requests = server.received_requests().await.expect("requests");
    let body: Value = serde_json::from_slice(&requests[0].body).expect("a JSON body");
    let instructions = body["messages"][0]["content"]
        .as_str()
        .expect("instructions");
    assert!(instructions.contains("Level: advanced:"));
    assert!(instructions.contains("The lesson has exactly 3 steps."));
    assert!(instructions.contains(&format!(
        "`{TOPIC}`, the command this lesson is about, is not installed on this system."
    )));
    assert!(instructions.contains("\nOS: "));
    assert!(instructions.contains("\nPractice lines are run by: "));
    assert!(!instructions.contains("Working directory"));
    assert_eq!(
        body["messages"][1]["content"],
        format!("Topic:\n```\n{TOPIC}\n```")
    );

    let file = sandbox
        .config_dir()
        .join("learn")
        .join(format!("{TOPIC}.json"));
    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(&file).expect("the lesson file"))
            .expect("JSON");
    assert_eq!(saved["schema_version"], 1);
    assert_eq!(saved["topic"], TOPIC);
    assert_eq!(saved["level"], "advanced");
    assert_eq!(saved["current_step"], 0);
    assert_eq!(saved["lesson"]["steps"].as_array().map(Vec::len), Some(2));
    assert_eq!(
        saved["steps"],
        json!([{"status": "pending", "attempts": 0}, {"status": "pending", "attempts": 0}])
    );
    assert!(
        saved["system"]
            .as_str()
            .is_some_and(|system| system.starts_with("OS: "))
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    // The saved lesson is listed, and read again without asking a model:
    // the server above answers once.
    let listed = learn(&sandbox, &server, &["--list"]).await;
    assert_eq!(listed.code, Some(0), "{}", listed.stderr);
    let rows: Vec<&str> = listed.stdout.lines().collect();
    assert_eq!(rows.len(), 2, "{}", listed.stdout);
    assert!(rows[0].starts_with("name"), "{}", rows[0]);
    assert!(
        rows[1].starts_with(TOPIC)
            && rows[1].contains("Meet zzqx")
            && rows[1].contains("step 1 of 2"),
        "{}",
        rows[1]
    );

    for resume in [&["--resume"][..], &["--resume", TOPIC, "--no-practice"][..]] {
        let again = learn(&sandbox, &server, resume).await;
        assert_eq!(again.code, Some(0), "{}", again.stderr);
        assert_eq!(again.stdout, DOCUMENT);
        assert_eq!(again.stderr, "");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn no_practice_never_saves_a_lesson_nor_replaces_one() {
    let server = provider(&lesson().to_string(), 5).await;
    let sandbox = Sandbox::new();
    let file = sandbox
        .config_dir()
        .join("learn")
        .join(format!("{TOPIC}.json"));

    let only_read = learn(&sandbox, &server, &[TOPIC, "--no-practice"]).await;
    assert_eq!(only_read.code, Some(0), "{}", only_read.stderr);
    assert_eq!(only_read.stdout, DOCUMENT);
    assert!(!only_read.stderr.contains("saved"), "{}", only_read.stderr);
    assert!(!sandbox.config_dir().join("learn").exists());

    // Without the option, in a pipe, the lesson is kept for practice.
    let first = learn(&sandbox, &server, &[TOPIC]).await;
    assert_eq!(first.code, Some(0), "{}", first.stderr);
    let mut saved: Value =
        serde_json::from_str(&std::fs::read_to_string(&file).expect("the lesson file"))
            .expect("JSON");

    saved["current_step"] = json!(1);
    saved["steps"][0]["status"] = json!("passed");
    let in_progress = format!("{saved:#}\n");
    std::fs::write(&file, &in_progress).expect("progress written");
    let again = learn(&sandbox, &server, &[TOPIC, "--no-practice"]).await;
    assert_eq!(again.code, Some(0), "{}", again.stderr);
    assert_eq!(again.stdout, DOCUMENT);
    assert!(!again.stderr.contains("saved"), "{}", again.stderr);
    assert_eq!(
        std::fs::read_to_string(&file).expect("the lesson file"),
        in_progress
    );

    saved["current_step"] = json!(2);
    saved["steps"][1]["status"] = json!("skipped");
    saved["finished_at"] = saved["opened_at"].clone();
    let finished = format!("{saved:#}\n");
    std::fs::write(&file, &finished).expect("completion written");
    let again = learn(&sandbox, &server, &[TOPIC, "--no-practice"]).await;
    assert_eq!(again.code, Some(0), "{}", again.stderr);
    assert_eq!(
        std::fs::read_to_string(&file).expect("the lesson file"),
        finished
    );

    // Nor does a lesson printed into a pipe without the option replace it.
    let piped = learn(&sandbox, &server, &[TOPIC]).await;
    assert_eq!(piped.code, Some(0), "{}", piped.stderr);
    assert_eq!(piped.stdout, DOCUMENT);
    assert_eq!(
        piped.stderr.lines().last(),
        Some("- this lesson is not saved; the completed one on this topic is kept")
    );
    assert_eq!(
        std::fs::read_to_string(&file).expect("the lesson file"),
        finished
    );
    let saved_files = std::fs::read_dir(sandbox.config_dir().join("learn"))
        .expect("the lessons' directory")
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .count();
    assert_eq!(saved_files, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_that_writes_no_usable_lesson_is_asked_twice_and_then_reported() {
    let server = provider("I would rather talk about something else.", 2).await;
    let sandbox = Sandbox::new();

    let run = learn(&sandbox, &server, &[TOPIC]).await;
    assert_eq!(run.code, Some(1));
    assert_eq!(run.stdout, "");
    assert!(
        run.stderr.ends_with(
            "Error: the model's lesson cannot be used: it holds no JSON object\n  \
             hint: run the command again, or try another model with `--model`\n"
        ),
        "{}",
        run.stderr
    );
    assert!(!sandbox.config_dir().join("learn").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn what_cannot_be_done_is_refused_before_any_model_is_asked() {
    let server = provider("unused", 0).await;
    let sandbox = Sandbox::new();

    let no_topic = learn(&sandbox, &server, &[]).await;
    assert_eq!(no_topic.code, Some(2));
    assert_eq!(no_topic.stdout, "");
    assert_eq!(
        no_topic.stderr,
        "Error: no topic to learn was given\n  \
         hint: name a command or a task: `gpterminal learn tar`\n"
    );

    let nothing_saved = learn(&sandbox, &server, &["--list"]).await;
    assert_eq!(nothing_saved.code, Some(0));
    assert_eq!(nothing_saved.stdout, "");
    assert_eq!(
        nothing_saved.stderr,
        "- no saved lessons; start one with `gpterminal learn <topic>`\n"
    );

    let nothing_to_resume = learn(&sandbox, &server, &["--resume"]).await;
    assert_eq!(nothing_to_resume.code, Some(1));
    assert_eq!(
        nothing_to_resume.stderr,
        "Error: no unfinished lesson to continue\n  \
         hint: start one with `gpterminal learn <topic>`\n"
    );

    let no_such = learn(&sandbox, &server, &["--resume", "../config"]).await;
    assert_eq!(no_such.code, Some(1));
    assert_eq!(
        no_such.stderr,
        "Error: no saved lesson is named `../config`\n  \
         hint: `gpterminal learn --list` shows the saved lessons\n"
    );

    for usage in [
        &["tar", "--list"][..],
        &["tar", "--resume", "tar"][..],
        &["tar", "--steps", "2"][..],
        &["tar", "--level", "expert"][..],
    ] {
        let refused = learn(&sandbox, &server, usage).await;
        assert_eq!(refused.code, Some(2), "{usage:?}: {}", refused.stderr);
        assert_eq!(refused.stdout, "");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lesson_that_cannot_be_saved_is_printed_all_the_same() {
    let server = provider(&lesson().to_string(), 1).await;
    let sandbox = Sandbox::new();
    // A file where the lessons' directory belongs: nothing can be saved.
    std::fs::create_dir_all(sandbox.config_dir()).unwrap();
    std::fs::write(sandbox.config_dir().join("learn"), "").unwrap();

    let run = learn(&sandbox, &server, &[TOPIC]).await;
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(run.stdout, DOCUMENT);
    let last = run.stderr.lines().last().unwrap_or_default();
    assert!(
        last.starts_with("! the lesson is not saved: cannot save the lesson to "),
        "{}",
        run.stderr
    );
}
