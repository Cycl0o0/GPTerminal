//! The commands that look after the installation and its saved state:
//! sessions, abort, memory, eval, stats, doctor, setup and update.

use std::path::PathBuf;

use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::support::{Finished, Sandbox, finish};

const OPENAI_KEY: &str = "sk-test-0123456789abcdefghij";

const CHAT: &str = r#"{"kind":"chat","name":"chat-one","updated_at":"2026-12-09T08:30:24Z",
  "chat":{"transcript":[{"role":"user","content":"hello","timestamp":"09:30"},
                        {"role":"assistant","content":"hi\nthere","timestamp":"09:30"}],
          "history":[{"role":"user","content":"hello"}]},
  "kept_by_a_newer_version":true}"#;
const AGENT: &str = r#"{"kind":"agent","name":"nightly","updated_at":"2026-12-07T02:00:00Z",
  "agent":{"objective":"audit the dependency tree","messages":[],"cwd":"/work","auto_approve":true,
           "completed":false,"summary":"","step_count":3}}"#;

fn write_session(sandbox: &Sandbox, name: &str, json: &str) -> PathBuf {
    let sessions = sandbox.config_dir().join("sessions");
    std::fs::create_dir_all(&sessions).expect("sessions directory");
    let file = sessions.join(format!("{name}.json"));
    std::fs::write(&file, json).expect("write session");
    file
}

/// Runs the binary off the async threads, which a mock server needs.
async fn run_blocking(mut command: assert_cmd::Command) -> Finished {
    tokio::task::spawn_blocking(move || finish(&mut command))
        .await
        .expect("the run does not panic")
}

#[test]
fn sessions_are_listed_shown_renamed_and_exported() {
    let sandbox = Sandbox::new();
    let empty = finish(&mut sandbox.run(&["sessions"]));
    assert_eq!((empty.code, empty.stdout.as_str()), (Some(0), ""));
    assert_eq!(empty.stderr, "- no saved sessions\n");

    write_session(&sandbox, "chat-one", CHAT);
    write_session(&sandbox, "nightly", AGENT);
    write_session(&sandbox, "broken", "{ not json");

    let list = finish(&mut sandbox.run(&["sessions", "list"]));
    assert_eq!(list.code, Some(0), "{}", list.stderr);
    let rows: Vec<&str> = list.stdout.lines().collect();
    assert_eq!(rows.len(), 3, "{}", list.stdout);
    assert!(
        rows[0].starts_with("name      kind   updated"),
        "{}",
        rows[0]
    );
    assert!(
        rows[1].starts_with("chat-one  chat   2026-12-"),
        "{}",
        rows[1]
    );
    assert!(rows[1].ends_with("  2 messages - hi there"), "{}", rows[1]);
    assert!(
        rows[2].ends_with("  in progress, 3 steps - audit the dependency tree"),
        "3.x showed nothing for an agent session: {}",
        rows[2]
    );
    assert!(
        list.stderr.starts_with("! cannot read broken.json: "),
        "{}",
        list.stderr
    );

    let json = finish(&mut sandbox.run(&["sessions", "--json"]));
    let listed: serde_json::Value = serde_json::from_str(&json.stdout).expect("JSON");
    assert_eq!(
        listed,
        serde_json::json!([
            {"name": "chat-one", "kind": "chat", "updated_at": "2026-12-09T08:30:24Z",
             "messages": 2, "preview": "hi there"},
            {"name": "nightly", "kind": "agent", "updated_at": "2026-12-07T02:00:00Z",
             "messages": 0, "preview": "audit the dependency tree", "completed": false, "steps": 3},
        ])
    );

    let raw = finish(&mut sandbox.run(&["sessions", "show", "chat-one", "--json", "--markdown"]));
    assert_eq!(
        raw.stdout,
        format!("{CHAT}\n"),
        "the file, unknown members included"
    );
    let markdown = finish(&mut sandbox.run(&["sessions", "show", "chat-one", "--markdown"]));
    assert!(
        markdown
            .stdout
            .starts_with("# Chat Session: chat-one\n\n**Date:** "),
        "{}",
        markdown.stdout
    );
    let facts = finish(&mut sandbox.run(&["sessions", "show", "nightly"]));
    assert!(
        facts
            .stdout
            .contains("status             in progress, 3 steps\n"),
        "{}",
        facts.stdout
    );

    // `--json` before the subcommand is the same option: `show` honours it,
    // and where there is no JSON to print it is a mistake, not a no-op.
    let before = finish(&mut sandbox.run(&["sessions", "--json", "show", "chat-one"]));
    assert_eq!(before.stdout, format!("{CHAT}\n"));
    let refused = finish(&mut sandbox.run(&["sessions", "--json", "rename", "chat-one", "other"]));
    assert_eq!((refused.code, refused.stdout.as_str()), (Some(2), ""));
    assert_eq!(
        refused.stderr,
        "Error: `sessions rename` has no JSON output\n  \
         hint: run `gpterminal sessions rename` without `--json`; the list and `show` have it\n"
    );

    let renamed = finish(&mut sandbox.run(&["sessions", "rename", "chat-one", "my chat!!"]));
    assert_eq!(renamed.stdout, "ok renamed session chat-one to my_chat\n");
    let missing = finish(&mut sandbox.run(&["sessions", "show", "chat-one"]));
    assert_eq!(missing.code, Some(1));
    assert_eq!(
        missing.stderr,
        "Error: session \"chat-one\" not found\n  hint: list saved sessions with `gpterminal sessions`\n"
    );
}

#[test]
fn a_session_shown_as_json_has_its_credentials_masked_and_in_words_not() {
    let sandbox = Sandbox::new();
    write_session(
        &sandbox,
        "keys",
        &format!(
            r#"{{"kind":"chat","name":"keys","chat":{{"transcript":[{{"role":"user","content":"my key is {OPENAI_KEY}","timestamp":"10:00"}}],"history":[]}}}}"#
        ),
    );

    let shown = finish(&mut sandbox.run(&["sessions", "show", "keys", "--json"]));
    assert_eq!(shown.code, Some(0), "{}", shown.stderr);
    let document: serde_json::Value = serde_json::from_str(&shown.stdout).expect("JSON");
    let said = document["chat"]["transcript"][0]["content"]
        .as_str()
        .expect("text");
    assert!(said.starts_with("my key is "), "{said}");
    assert!(!said.contains(OPENAI_KEY), "{said}");

    // The user's own conversation, read on their own terminal (A10).
    let markdown = finish(&mut sandbox.run(&["sessions", "show", "keys", "--markdown"]));
    assert!(markdown.stdout.contains(OPENAI_KEY), "{}", markdown.stdout);
}

#[test]
fn json_output_parses_whatever_characters_the_state_holds() {
    // Characters a serialiser writes as they are and the terminal layer
    // spells `\u{..}`: isolates, a line separator, DEL.
    let text = "the file \u{2068}report.pdf\u{2069} is\u{2028}ready\u{7f}";
    let session = format!(
        r#"{{"kind":"chat","name":"marked","updated_at":"2026-12-09T08:30:24Z","chat":{{"transcript":[{{"role":"assistant","content":"{text}"}}]}}}}"#
    );
    let sandbox = Sandbox::new();
    write_session(&sandbox, "marked", &session);
    sandbox.write_config("model: \"gpt\\u2028x\"\n");

    let list = finish(&mut sandbox.run(&["sessions", "--json"]));
    assert!(list.stdout.is_ascii(), "{}", list.stdout);
    let listed: serde_json::Value = serde_json::from_str(&list.stdout).expect("JSON");
    assert_eq!(
        listed[0]["preview"],
        "the file \u{2068}report.pdf\u{2069} is ready"
    );

    let shown = finish(&mut sandbox.run(&["sessions", "show", "marked", "--json"]));
    assert!(shown.stdout.is_ascii(), "{}", shown.stdout);
    let document: serde_json::Value = serde_json::from_str(&shown.stdout).expect("JSON");
    let stored: serde_json::Value = serde_json::from_str(&session).expect("JSON");
    assert_eq!(document, stored);

    let mut report = doctor(&sandbox, &["--json"]);
    report.env("OPENAI_API_KEY", OPENAI_KEY);
    let report = finish(&mut report);
    assert!(report.stdout.is_ascii(), "{}", report.stdout);
    let report: serde_json::Value = serde_json::from_str(&report.stdout).expect("JSON");
    assert_eq!(report["checks"][1]["detail"], "gpt\u{2028}x");
}

#[test]
fn a_file_the_list_cannot_read_is_deleted_like_a_session() {
    let sandbox = Sandbox::new();
    let broken = write_session(&sandbox, "broken", "{ not json");
    let misnamed = write_session(&sandbox, "my chat", CHAT);

    let list = finish(&mut sandbox.run(&["sessions"]));
    assert!(
        list.stderr.contains("! cannot read broken.json: ")
            && list
                .stderr
                .contains("! cannot read my chat.json: the file name is not a valid session name"),
        "{}",
        list.stderr
    );

    let asked = finish(&mut sandbox.run(&["sessions", "delete", "my chat"]));
    assert_eq!(asked.code, Some(1));
    assert!(
        asked
            .stderr
            .contains("Delete the unreadable session file my chat.json for good?"),
        "{}",
        asked.stderr
    );
    assert!(misnamed.exists());

    let deleted = finish(&mut sandbox.run(&["sessions", "delete", "my chat", "--yes"]));
    assert_eq!(
        (deleted.code, deleted.stdout.as_str()),
        (Some(0), "ok deleted the session file my chat.json\n"),
        "{}",
        deleted.stderr
    );
    assert!(!misnamed.exists());

    let aborted = finish(&mut sandbox.run(&["abort", "broken", "-y"]));
    assert_eq!(
        (aborted.code, aborted.stdout.as_str()),
        (Some(0), "ok deleted the session file broken.json\n"),
        "{}",
        aborted.stderr
    );
    assert!(!broken.exists());

    let list = finish(&mut sandbox.run(&["sessions"]));
    assert_eq!(list.stderr, "- no saved sessions\n");
}

#[test]
fn a_session_is_deleted_only_with_a_yes() {
    let sandbox = Sandbox::new();
    let chat = write_session(&sandbox, "chat-one", CHAT);
    let agent = write_session(&sandbox, "nightly", AGENT);

    // No terminal, no `--yes`: nothing is deleted, and that is a failure.
    for args in [
        &["sessions", "delete", "chat-one"][..],
        &["sessions", "rm", "chat-one"],
        &["abort", "chat-one"],
    ] {
        let run = finish(&mut sandbox.run(args));
        assert_eq!(run.code, Some(1), "{args:?}");
        assert_eq!(run.stdout, "", "{args:?}");
        assert!(
            run.stderr
                .contains("Delete the chat session chat-one for good?  no (no terminal to ask on)"),
            "{}",
            run.stderr
        );
        assert!(
            run.stderr
                .ends_with("- nothing was deleted; pass `--yes` to delete without being asked\n"),
            "{}",
            run.stderr
        );
        assert!(chat.exists(), "{args:?}");
    }

    let deleted = finish(&mut sandbox.run(&["sessions", "remove", "chat-one", "--force"]));
    assert_eq!(
        (
            deleted.code,
            deleted.stdout.as_str(),
            deleted.stderr.as_str()
        ),
        (Some(0), "ok deleted session chat-one\n", "")
    );
    assert!(!chat.exists());

    let aborted = finish(&mut sandbox.run(&["abort", "-y", "nightly"]));
    assert_eq!(
        (aborted.code, aborted.stdout.as_str()),
        (Some(0), "ok deleted session nightly\n")
    );
    assert!(!agent.exists());

    let gone = finish(&mut sandbox.run(&["abort", "nightly", "--yes"]));
    assert_eq!(gone.code, Some(1));
    assert!(
        gone.stderr
            .starts_with("Error: session \"nightly\" not found\n"),
        "{}",
        gone.stderr
    );
}

#[test]
fn memory_is_set_listed_searched_and_cleared() {
    let sandbox = Sandbox::new();
    let nothing = finish(&mut sandbox.run(&["memory"]));
    assert_eq!((nothing.code, nothing.stdout.as_str()), (Some(0), ""));
    assert!(nothing.stderr.starts_with("- nothing is remembered yet"));

    let saved = finish(&mut sandbox.run(&["memory", "set", "editor", "I", "use", "neovim"]));
    assert_eq!(saved.stdout, "ok saved editor = I use neovim\n");
    finish(&mut sandbox.run(&["memory", "set", "lang", "rust"]));
    let listed = finish(&mut sandbox.run(&["memory", "list"]));
    assert_eq!(listed.stdout, "editor  I use neovim\nlang    rust\n");
    let found = finish(&mut sandbox.run(&["memory", "search", "NEOVIM"]));
    assert_eq!(found.stdout, "editor  I use neovim\n");

    let empty_key = finish(&mut sandbox.run(&["memory", "set", " ", "v"]));
    assert_eq!(empty_key.code, Some(1), "3.x printed `Saved:  = v`");
    assert_eq!(empty_key.stderr, "Error: memory key cannot be empty\n");

    let unknown = finish(&mut sandbox.run(&["memory", "delete", "editr"]));
    assert_eq!(unknown.code, Some(1), "3.x exited 0");
    assert_eq!(
        unknown.stderr,
        "Error: no memory with the key \"editr\"\n  hint: did you mean `editor`?\n"
    );

    let unasked = finish(&mut sandbox.run(&["memory", "clear"]));
    assert_eq!(unasked.code, Some(1), "3.x cleared without a word");
    assert!(
        unasked
            .stderr
            .contains("Delete all 2 memories for good?  no (no terminal to ask on)"),
        "{}",
        unasked.stderr
    );
    assert_eq!(
        finish(&mut sandbox.run(&["memory", "list"])).stdout,
        "editor  I use neovim\nlang    rust\n"
    );

    let cleared = finish(&mut sandbox.run(&["memory", "clear", "--yes"]));
    assert_eq!(
        (
            cleared.code,
            cleared.stdout.as_str(),
            cleared.stderr.as_str()
        ),
        (Some(0), "ok deleted 2 memories\n", "")
    );
    let file = std::fs::read_to_string(sandbox.config_dir().join("memory.json")).expect("read");
    let stored: serde_json::Value = serde_json::from_str(&file).expect("JSON");
    assert_eq!(stored["entries"].as_array().map(Vec::len), Some(0));
}

#[test]
fn the_policy_suite_keeps_its_report_and_its_three_exit_statuses() {
    let sandbox = Sandbox::new();
    let built_in = finish(&mut sandbox.run(&["eval"]));
    assert_eq!(built_in.code, Some(0), "{}", built_in.stdout);
    assert!(
        built_in.stdout.starts_with("Policy eval: "),
        "{}",
        built_in.stdout
    );
    assert!(built_in.stdout.ends_with(" passed\nAll cases passed.\n"));

    let fixture = sandbox.config_dir().join("cases.json");
    std::fs::create_dir_all(sandbox.config_dir()).expect("state directory");
    std::fs::write(
        &fixture,
        r#"[{"name":"list","command":"ls","expect":"allowed"},
            {"name":"wipe","command":"rm -rf /","expect":"allowed"}]"#,
    )
    .expect("write fixture");
    let path = fixture.to_string_lossy().into_owned();
    let failing = finish(&mut sandbox.run(&["eval", "--fixture", &path]));
    assert_eq!(failing.code, Some(1));
    assert_eq!(
        failing.stdout,
        "Policy eval: 1/2 passed\n  \u{2717} wipe: \"rm -rf /\" expected allowed, got denied\n1 FAILED.\n"
    );

    let json = finish(&mut sandbox.run(&["eval", "--json", "--fixture", &path]));
    assert_eq!(json.code, Some(1));
    let report: serde_json::Value = serde_json::from_str(&json.stdout).expect("JSON");
    assert_eq!(report["ok"], false);
    assert_eq!(
        (&report["total"], &report["passed"], &report["failed"]),
        (&2.into(), &1.into(), &1.into())
    );
    assert_eq!(
        report["results"][0],
        serde_json::json!({"name": "list", "command": "ls", "expected": "allowed", "got": "allowed", "pass": true})
    );
    assert_eq!(report["results"][1]["got"], "denied");
    assert!(report["results"][1]["reasons"].is_array());

    std::fs::write(&fixture, "[]").expect("write fixture");
    let empty = finish(&mut sandbox.run(&["eval", "--fixture", &path]));
    assert_eq!(empty.code, Some(2), "3.x passed an empty fixture");
    assert_eq!(empty.stdout, "");
    assert!(
        empty
            .stderr
            .starts_with("Error: eval fixture has no cases\n"),
        "{}",
        empty.stderr
    );
    let absent = finish(&mut sandbox.run(&["eval", "--fixture", "no-such-file.json"]));
    assert_eq!(absent.code, Some(2));
    assert!(
        absent
            .stderr
            .starts_with("Error: cannot read the fixture no-such-file.json\n"),
        "{}",
        absent.stderr
    );
}

#[test]
fn stats_summarises_the_month_and_says_so_when_there_is_none() {
    let sandbox = Sandbox::new();
    let empty = finish(&mut sandbox.run(&["stats"]));
    assert_eq!((empty.code, empty.stdout.as_str()), (Some(0), ""));
    assert!(
        empty.stderr.starts_with("- no usage recorded for "),
        "{}",
        empty.stderr
    );

    // The month in the file has to be the current one, which the empty
    // report has just named.
    let month: String = finish(&mut sandbox.run(&["stats", "--json"]))
        .stdout
        .parse::<serde_json::Value>()
        .expect("JSON")["month"]
        .as_str()
        .expect("a month")
        .to_string();
    let usage = serde_json::json!({
        "month": month,
        "total_cost": 1.23456,
        "input_tokens": 120_000,
        "output_tokens": 45_000,
        "calls": 37,
        "image_cost": 0.084,
        "images_generated": 2,
        "daily_costs": {format!("{month}-01"): 0.5, format!("{month}-08"): 0.73456},
        "command_usage": {
            "review": {"count": 5, "input_tokens": 9_000, "output_tokens": 1_000, "cost": 0.05},
            "chat": {"count": 20, "input_tokens": 80_000, "output_tokens": 30_000, "cost": 0.9},
            "template:explain-the-diff": {"count": 5, "input_tokens": 10_000, "output_tokens": 5_000, "cost": 0.02},
        },
    });
    sandbox.write_config("cost_limit: 2\n");
    std::fs::write(sandbox.config_dir().join("usage.json"), usage.to_string())
        .expect("write usage");

    let summary = finish(&mut sandbox.run(&["stats"]));
    assert_eq!(summary.code, Some(0), "{}", summary.stderr);
    assert_eq!(
        summary.stdout,
        format!(
            "month   {month}\n\
             cost    $1.23\n\
             budget  $2.00 (61.7% used)\n\
             calls   37\n\
             tokens  165000 (120000 in, 45000 out)\n\
             images  2 ($0.084)\n\
             \n\
             Commands\n\
             command                    calls  tokens  cost\n\
             chat                       20     110000  $0.90\n\
             review                     5      10000   $0.05\n\
             template:explain-the-diff  5      15000   $0.02\n\
             \n\
             Days\n\
             day         cost\n\
             {month}-01  $0.50\n\
             {month}-08  $0.735\n"
        )
    );

    let json = finish(&mut sandbox.run(&["stats", "--json"]));
    let report: serde_json::Value = serde_json::from_str(&json.stdout).expect("JSON");
    assert_eq!(report["calls"], 37);
    assert_eq!(report["total_tokens"], 165_000);
    assert_eq!(report["cost_limit"], 2.0);
    assert_eq!(report["commands"][0]["name"], "chat");
    assert_eq!(report["commands"][2]["name"], "template:explain-the-diff");

    let dashboard = finish(&mut sandbox.run(&["stats", "--tui"]));
    assert_eq!(dashboard.code, Some(2), "3.x: could not open a new TTY");
    assert!(
        dashboard
            .stderr
            .starts_with("Error: the dashboard needs a terminal\n  hint: "),
        "{}",
        dashboard.stderr
    );
}

/// `doctor` in a sandbox whose home directory and shell are the sandbox's
/// own, so that the report says nothing about the machine the tests run on.
fn doctor(sandbox: &Sandbox, args: &[&str]) -> assert_cmd::Command {
    let home = sandbox
        .config_dir()
        .parent()
        .expect("the state directory is inside the sandbox")
        .to_path_buf();
    let mut command = sandbox.run(&[&["doctor"][..], args].concat());
    command
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("SHELL", "/bin/zsh")
        .env_remove("ZDOTDIR");
    command
}

#[test]
fn doctor_fails_only_on_what_stops_the_program_from_working() {
    let sandbox = Sandbox::new();
    let unconfigured = finish(&mut doctor(&sandbox, &[]));
    assert_eq!(unconfigured.code, Some(1));
    assert!(
        unconfigured.stdout.starts_with(
            "x  provider           no API key configured for openai; run `gpterminal setup` or set OPENAI_API_KEY\n"
        ),
        "{}",
        unconfigured.stdout
    );
    // The glyphs of this locale are `ok`, `!` and `x`: the names stand in
    // one column under all three.
    let rows: Vec<&str> = unconfigured
        .stdout
        .lines()
        .take_while(|line| !line.is_empty())
        .filter(|line| !line.starts_with(' '))
        .collect();
    assert!(
        rows.iter().any(|row| row.starts_with("ok "))
            && rows.iter().any(|row| row.starts_with("!  ")),
        "{rows:?}"
    );
    for row in rows {
        assert!(
            row.as_bytes()[2] == b' ' && row.as_bytes()[3] != b' ',
            "{row}"
        );
    }
    assert!(
        unconfigured
            .stdout
            .contains("\n\nx 1 required check failed"),
        "{}",
        unconfigured.stdout
    );

    // 3.x failed this documented setup: a local server needs no key.
    let mut local = doctor(&sandbox, &["--json"]);
    local.env("OPENAI_API_BASE_URL", "http://localhost:11434/v1");
    let local = finish(&mut local);
    assert_eq!(local.code, Some(0), "{}", local.stdout);
    let report: serde_json::Value = serde_json::from_str(&local.stdout).expect("JSON");
    assert_eq!(report["ok"], true);
    let checks = report["checks"].as_array().expect("checks");
    let names: Vec<&str> = checks
        .iter()
        .map(|check| check["name"].as_str().expect("a name"))
        .collect();
    assert_eq!(
        names[..8],
        [
            "provider",
            "model",
            "config_file",
            "exec_policy",
            "redaction",
            "mcp_allowlist",
            "git",
            "workspace"
        ],
        "the 3.x checks, in the 3.x order"
    );
    for check in checks {
        let members: Vec<&String> = check.as_object().expect("an object").keys().collect();
        assert_eq!(members, ["detail", "name", "status"]);
        assert!(
            ["ok", "warn", "fail"].contains(&check["status"].as_str().expect("a status")),
            "{check}"
        );
    }

    sandbox.write_config("model: [unclosed\n");
    let mut broken = doctor(&sandbox, &["--json"]);
    broken.env("OPENAI_API_KEY", OPENAI_KEY);
    let broken = finish(&mut broken);
    assert_eq!(broken.code, Some(1), "3.x called an unparsable file fine");
    let report: serde_json::Value = serde_json::from_str(&broken.stdout).expect("JSON");
    assert_eq!(report["checks"][0]["status"], "ok");
    assert_eq!(report["checks"][2]["name"], "config_file");
    assert_eq!(report["checks"][2]["status"], "fail");
    assert!(!broken.stdout.contains(OPENAI_KEY));
}

/// An unknown provider in the file and a variable with an invalid
/// value are failing checks of a report, not a run that prints nothing.
#[test]
fn doctor_reports_an_unknown_provider_and_an_invalid_variable() {
    let sandbox = Sandbox::new();
    sandbox.write_config("provider: claude\nmodel: from-the-file\n");
    let unknown = finish(&mut doctor(&sandbox, &["--json"]));
    assert_eq!(unknown.code, Some(1), "{}", unknown.stderr);
    let report: serde_json::Value = serde_json::from_str(&unknown.stdout).expect("JSON");
    let check = |name: &str| {
        report["checks"]
            .as_array()
            .expect("checks")
            .iter()
            .find(|check| check["name"] == name)
            .cloned()
            .unwrap_or_else(|| panic!("no {name} check in {report}"))
    };
    let config_file = check("config_file");
    assert_eq!(config_file["status"], "fail");
    let detail = config_file["detail"].as_str().expect("a detail");
    assert!(
        detail.contains("provider must be one of") && detail.contains("config unset provider"),
        "{detail}"
    );
    // The rest of the file still counts.
    assert!(
        check("model")["detail"]
            .as_str()
            .is_some_and(|detail| detail.starts_with("from-the-file")),
        "{report}"
    );

    std::fs::remove_file(sandbox.config_file()).expect("remove the file");
    let mut variable = doctor(&sandbox, &[]);
    variable.env("GPTERMINAL_PROVIDER", "bogus");
    let variable = finish(&mut variable);
    assert_eq!(variable.code, Some(1), "{}", variable.stderr);
    assert!(
        variable.stdout.contains(
            "x  config_file        GPTERMINAL_PROVIDER: provider must be one of: openai, anthropic, gemini, openclaw"
        ),
        "{}",
        variable.stdout
    );
    assert!(
        variable
            .stdout
            .contains("unset GPTERMINAL_PROVIDER or give it a valid value"),
        "{}",
        variable.stdout
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn doctor_online_makes_one_request_and_reports_a_refused_key() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .and(header("authorization", format!("Bearer {OPENAI_KEY}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "object": "list",
            "data": [{"id": "local-large"}],
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
            "error": {"message": "Incorrect API key provided", "code": "invalid_api_key"},
        })))
        .expect(1)
        .mount(&server)
        .await;
    let base_url = format!("{}/v1", server.uri());
    let sandbox = Sandbox::new();

    let mut accepted = doctor(&sandbox, &["--online", "--json"]);
    accepted
        .env("OPENAI_API_BASE_URL", &base_url)
        .env("OPENAI_API_KEY", OPENAI_KEY);
    let accepted = run_blocking(accepted).await;
    assert_eq!(accepted.code, Some(0), "{}", accepted.stdout);
    let report: serde_json::Value = serde_json::from_str(&accepted.stdout).expect("JSON");
    let last = report["checks"]
        .as_array()
        .expect("checks")
        .last()
        .expect("a check");
    assert_eq!(
        last,
        &serde_json::json!({
            "name": "online",
            "status": "ok",
            "detail": "the openai endpoint answered and lists 1 model",
        })
    );

    let mut refused = doctor(&sandbox, &["--online"]);
    refused
        .env("OPENAI_API_BASE_URL", &base_url)
        .env("OPENAI_API_KEY", "sk-test-another-0123456789abcdef");
    let refused = run_blocking(refused).await;
    assert_eq!(refused.code, Some(1));
    assert!(
        refused.stdout.contains("\nx  online "),
        "{}",
        refused.stdout
    );
    assert!(refused.stdout.contains("401"), "{}", refused.stdout);
    assert!(
        !refused.stdout.contains("sk-test-another"),
        "{}",
        refused.stdout
    );
}

#[test]
fn setup_says_what_to_do_instead_where_there_is_no_terminal() {
    let sandbox = Sandbox::new();
    let run = finish(&mut sandbox.run(&["setup"]));
    assert_eq!(run.code, Some(2), "3.x: could not open a new TTY, status 1");
    assert_eq!(run.stdout, "");
    assert_eq!(
        run.stderr,
        "Error: setup asks questions and needs a terminal\n  \
         hint: without one, set each value with `gpterminal config set <key> <value>`; \
         a key can be piped in, as in `gpterminal config set api_key < keyfile`\n"
    );
    assert!(!sandbox.config_file().exists());
}

#[test]
fn update_reports_a_lookup_that_cannot_be_made_and_installs_nothing() {
    // A proxy nobody listens on: the lookup ends at this machine, whatever
    // network it is on.
    let unused = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let proxy = format!("http://{}", unused.local_addr().expect("address"));
    drop(unused);

    let sandbox = Sandbox::new();
    let offline = |args: &[&str]| {
        let mut command = sandbox.run(args);
        command
            .env("HTTPS_PROXY", &proxy)
            .env("ALL_PROXY", &proxy)
            .env_remove("NO_PROXY")
            .env_remove("no_proxy");
        finish(&mut command)
    };
    let mut lookups = vec![&["update", "--check"][..], &["update", "--check", "--json"]];
    if !cfg!(debug_assertions) {
        lookups.push(&["update"]);
    }
    for args in lookups {
        let run = offline(args);
        assert_eq!(run.code, Some(1), "{args:?}");
        assert_eq!(run.stdout, "", "{args:?}");
        assert!(
            run.stderr
                .starts_with("Error: cannot reach GitHub to look for a release\n"),
            "{}",
            run.stderr
        );
        assert!(
            run.stderr.contains(
                "\n  hint: check the connection; the releases are also at https://github.com/Cycl0o0/GPTerminal/releases\n"
            ),
            "{}",
            run.stderr
        );
    }

    // The binary under test is a development build unless the tests are
    // run for a release, and such a build looks nothing up to install.
    if cfg!(debug_assertions) {
        let run = offline(&["update"]);
        assert_eq!(run.code, Some(1));
        assert_eq!(
            run.stderr,
            "Error: this is a development build, which `update` does not replace\n  \
             hint: `gpterminal update --check` reports the latest release; \
             install one from https://github.com/Cycl0o0/GPTerminal/releases\n"
        );
    }
}
