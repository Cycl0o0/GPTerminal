use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::support::{Sandbox, finish};

const OPENAI_KEY: &str = "sk-test-0123456789abcdefghij";

#[test]
fn set_get_and_unset_round_trip_through_the_file() {
    let sandbox = Sandbox::new();

    let set = finish(&mut sandbox.run(&["config", "set", "Model", " gpt-x "]));
    assert_eq!(set.code, Some(0), "{}", set.stderr);
    assert_eq!(set.stdout, "ok saved model = gpt-x\n");
    assert_eq!(set.stderr, "");
    assert_eq!(sandbox.read_config(), "model: gpt-x\n");

    let get = finish(&mut sandbox.run(&["config", "get", "model"]));
    assert_eq!((get.code, get.stdout.as_str()), (Some(0), "gpt-x\n"));

    let unset = finish(&mut sandbox.run(&["config", "unset", "model"]));
    assert_eq!(unset.code, Some(0));
    assert!(
        unset.stdout.starts_with("ok removed model from "),
        "{}",
        unset.stdout
    );
    let again = finish(&mut sandbox.run(&["config", "unset", "model"]));
    assert_eq!(again.code, Some(0));
    assert!(
        again.stdout.starts_with("- model is not set in "),
        "{}",
        again.stdout
    );

    let default = finish(&mut sandbox.run(&["config", "get", "model"]));
    assert_eq!(default.stdout, "gpt-6.2-sol\n");
    let unset_value = finish(&mut sandbox.run(&["config", "get", "temperature"]));
    assert_eq!(
        (unset_value.code, unset_value.stdout.as_str()),
        (Some(0), "\n")
    );
}

#[cfg(unix)]
#[test]
fn the_config_file_and_its_directory_are_private() {
    use std::os::unix::fs::PermissionsExt;

    let sandbox = Sandbox::new();
    finish(&mut sandbox.run(&["config", "set", "api_key", OPENAI_KEY]));
    let mode = |path: std::path::PathBuf| {
        std::fs::metadata(path).expect("stat").permissions().mode() & 0o777
    };
    assert_eq!(mode(sandbox.config_file()), 0o600);
    assert_eq!(mode(sandbox.config_dir()), 0o700);
}

#[test]
fn values_are_validated_before_anything_is_written() {
    let sandbox = Sandbox::new();
    let cases: [(&[&str], &str); 7] = [
        (
            &["temperature", "9"],
            "Error: temperature must be between 0 and 2\n",
        ),
        (
            &["max_tokens", "-5"],
            "Error: max_tokens must be 1 or greater\n",
        ),
        (
            &["auto_compact", "yes"],
            "Error: auto_compact must be true or false\n",
        ),
        (
            &["cost_limit", "NaN"],
            "Error: cost_limit must be a number, 0 or greater\n",
        ),
        (
            &["api_base_url", "notaurl"],
            "Error: api_base_url must be a URL starting with http:// or https://\n",
        ),
        (
            &["provider", "claude"],
            "Error: provider must be one of: openai, anthropic, gemini, openclaw\n",
        ),
        (&["model", "  "], "Error: model must not be empty\n"),
    ];
    for (arguments, expected) in cases {
        let run = finish(sandbox.run(&["config", "set"]).args(arguments));
        assert_eq!(run.code, Some(1), "{arguments:?}");
        assert_eq!(run.stdout, "", "{arguments:?}");
        assert_eq!(run.stderr, expected, "{arguments:?}");
    }
    assert!(!sandbox.config_file().exists());

    let unknown = finish(&mut sandbox.run(&["config", "set", "colour", "blue"]));
    assert_eq!(unknown.code, Some(1));
    assert_eq!(
        unknown.stderr,
        "Error: unknown setting \"colour\"\n  hint: run `gpterminal config list` to see every setting\n"
    );
    let get = finish(&mut sandbox.run(&["config", "get", "colour"]));
    assert_eq!(get.stderr, unknown.stderr);

    let missing = finish(&mut sandbox.run(&["config", "set", "model"]));
    assert_eq!(missing.code, Some(2));
    assert_eq!(
        missing.stderr,
        "Error: missing a value for model\n  hint: usage: gpterminal config set model <value>\n"
    );
}

#[test]
fn a_secret_is_never_echoed_and_can_come_from_standard_input() {
    let sandbox = Sandbox::new();

    let from_argument = finish(&mut sandbox.run(&["config", "set", "api_key", OPENAI_KEY]));
    assert_eq!(from_argument.stdout, "ok saved api_key = sk-t...ghij\n");

    let from_stdin = finish(
        sandbox
            .run(&["config", "set", "anthropic_api_key"])
            .write_stdin("sk-ant-0123456789abcdefghijklmn\n"),
    );
    assert_eq!(from_stdin.code, Some(0), "{}", from_stdin.stderr);
    assert_eq!(
        from_stdin.stdout,
        "ok saved anthropic_api_key = sk-a...klmn\n"
    );

    let password = finish(
        sandbox
            .run(&["config", "set-openclaw-password"])
            .write_stdin("hunter2secret"),
    );
    assert_eq!(password.stdout, "ok saved openclaw_password = ****\n");

    let stored = sandbox.read_config();
    assert!(
        stored.contains("api_key: sk-test-0123456789abcdefghij\n"),
        "{stored}"
    );
    assert!(stored.contains("anthropic_api_key: sk-ant-0123456789abcdefghijklmn\n"));
    assert!(stored.contains("openclaw_password: hunter2secret\n"));

    for args in [
        &["config", "get", "api_key"][..],
        &["config", "list"],
        &["config", "list", "--json"],
        &["config", "show"],
        &["config"],
    ] {
        let run = finish(&mut sandbox.run(args));
        assert_eq!(run.code, Some(0), "{args:?}");
        let shown = format!("{}{}", run.stdout, run.stderr);
        for secret in [
            OPENAI_KEY,
            "sk-ant-0123456789abcdefghijklmn",
            "hunter2secret",
        ] {
            assert!(!shown.contains(secret), "{args:?} shows {secret}");
        }
    }
    assert_eq!(
        finish(&mut sandbox.run(&["config", "get", "api_key"])).stdout,
        "sk-t...ghij\n"
    );

    let nothing = finish(&mut sandbox.run(&["config", "set", "gemini_api_key"]));
    assert_eq!(nothing.code, Some(1));
    assert!(
        nothing
            .stderr
            .starts_with("Error: no value given for gemini_api_key\n")
    );
}

#[test]
fn a_piped_secret_that_is_too_long_or_has_several_lines_is_refused_not_stored() {
    let sandbox = Sandbox::new();
    let kept = "api_key: sk-kept-0123456789abcdefghij\n";
    sandbox.write_config(kept);

    let too_long = finish(
        sandbox
            .run(&["config", "set", "api_key"])
            .write_stdin("a".repeat(200_000)),
    );
    assert_eq!(too_long.code, Some(1));
    assert_eq!(too_long.stdout, "");
    assert!(
        too_long
            .stderr
            .starts_with("Error: the value for api_key is longer than 64 KiB\n"),
        "{}",
        too_long.stderr
    );

    let two_lines = finish(
        sandbox
            .run(&["config", "set", "api_key"])
            .write_stdin("sk-line-one-0123456789abcdef\nsk-line-two-0123456789abcdef\n"),
    );
    assert_eq!(two_lines.code, Some(1));
    assert_eq!(two_lines.stdout, "");
    assert!(
        two_lines
            .stderr
            .starts_with("Error: api_key must be a single line\n"),
        "{}",
        two_lines.stderr
    );
    assert!(
        !two_lines.stderr.contains("sk-line"),
        "{}",
        two_lines.stderr
    );

    assert_eq!(sandbox.read_config(), kept);

    // The line end `echo` adds, in either form, is not part of the value.
    let with_line_end = finish(
        sandbox
            .run(&["config", "set", "api_key"])
            .write_stdin("sk-new-0123456789abcdefghijk\r\n"),
    );
    assert_eq!(with_line_end.code, Some(0), "{}", with_line_end.stderr);
    assert_eq!(
        sandbox.read_config(),
        "api_key: sk-new-0123456789abcdefghijk\n"
    );
}

#[test]
fn an_unset_secret_is_shown_as_unset_not_as_a_mask() {
    let sandbox = Sandbox::new();
    let get = finish(&mut sandbox.run(&["config", "get", "api_key"]));
    assert_eq!(get.stdout, "\n");
    let list = finish(&mut sandbox.run(&["config", "list"]));
    let line = list
        .stdout
        .lines()
        .find(|line| line.starts_with("api_key "))
        .expect("api_key is listed");
    assert!(line.contains("= (unset) "), "{line}");
    assert!(!list.stdout.contains("****"));
}

#[test]
fn the_3x_set_commands_write_the_same_settings_with_the_same_checks() {
    let sandbox = Sandbox::new();
    let writes: [(&str, &str, &str); 6] = [
        (
            "set-provider",
            "Anthropic",
            "ok saved provider = anthropic\n",
        ),
        ("set-model", "claude-x", "ok saved model = claude-x\n"),
        ("set-key", OPENAI_KEY, "ok saved api_key = sk-t...ghij\n"),
        ("set-t2s-voice", "cedar", "ok saved t2s_voice = cedar\n"),
        (
            "set-realtime-url",
            "wss://example.test/v1/realtime",
            "ok saved realtime_url = wss://example.test/v1/realtime\n",
        ),
        (
            "set-openclaw-agent",
            "main",
            "ok saved openclaw_agent = main\n",
        ),
    ];
    for (command, value, expected) in writes {
        let run = finish(&mut sandbox.run(&["config", command, value]));
        assert_eq!(run.code, Some(0), "{command}: {}", run.stderr);
        assert_eq!(run.stdout, expected, "{command}");
    }

    let empty_model = finish(&mut sandbox.run(&["config", "set-model", ""]));
    assert_eq!(empty_model.code, Some(1));
    assert_eq!(empty_model.stderr, "Error: model must not be empty\n");
    let wrong_scheme = finish(&mut sandbox.run(&["config", "set-s2t-url", "wss://x.test"]));
    assert_eq!(wrong_scheme.code, Some(1));
    assert_eq!(
        wrong_scheme.stderr,
        "Error: s2t_base_url must be a URL starting with http:// or https://\n"
    );

    let help = finish(&mut sandbox.run(&["config", "--help"]));
    assert!(!help.stdout.contains("set-key"), "{}", help.stdout);
    assert!(help.stdout.contains("\n  unset "));
}

#[test]
fn list_keeps_the_3x_line_shape_and_offers_json() {
    let sandbox = Sandbox::new();
    finish(&mut sandbox.run(&["config", "set", "effort", "HIGH"]));

    let list = finish(&mut sandbox.run(&["config", "list"]));
    assert_eq!(list.code, Some(0));
    let lines: Vec<&str> = list.stdout.lines().collect();
    assert_eq!(lines.len(), gpterminal_core::settings::KEYS.len());
    for (line, key) in lines.iter().zip(gpterminal_core::settings::KEYS) {
        assert!(
            line.starts_with(&format!("{} ", key.name)) && line.contains(" = "),
            "{line}"
        );
    }
    let effort = lines
        .iter()
        .find(|line| line.starts_with("effort "))
        .expect("effort is listed");
    assert!(effort.contains("= high "), "{effort}");
    assert!(
        effort.ends_with("Reasoning effort [none|minimal|low|medium|high|max]"),
        "{effort}"
    );

    let json = finish(&mut sandbox.run(&["config", "list", "--json"]));
    assert_eq!(json.code, Some(0));
    let entries: serde_json::Value = serde_json::from_str(&json.stdout).expect("JSON on stdout");
    let entries = entries.as_array().expect("an array");
    assert_eq!(entries.len(), lines.len());
    assert_eq!(entries[0]["key"], "provider");
    let effort = entries
        .iter()
        .find(|entry| entry["key"] == "effort")
        .expect("effort");
    assert_eq!(effort["value"], "high");
    assert_eq!(effort["source"], "file");
}

#[test]
fn list_json_stays_json_whatever_a_value_holds() {
    let sandbox = Sandbox::new();
    // YAML escapes: a line separator, a right-to-left override, DEL and a
    // line break inside the model's name.
    sandbox.write_config("model: \"line \\u2028 override \\u202e del \\x7f break \\n end\"\n");
    let json = finish(&mut sandbox.run(&["config", "list", "--json"]));
    assert_eq!(json.code, Some(0), "{}", json.stderr);
    let entries: serde_json::Value = serde_json::from_str(&json.stdout).expect("JSON on stdout");
    let model = entries
        .as_array()
        .expect("an array")
        .iter()
        .find(|entry| entry["key"] == "model")
        .expect("model is listed");
    assert_eq!(
        model["value"],
        "line \u{2028} override \u{202e} del \u{7f} break \n end"
    );
}

#[test]
fn show_gives_every_setting_its_source_the_endpoints_and_the_file() {
    let sandbox = Sandbox::new();
    sandbox.write_config(
        "provider: anthropic\nanthropic_api_key: sk-ant-0123456789abcdefghijklmn\ntemperature: hot\nfuture_key: kept\n",
    );
    let run = finish(
        sandbox
            .run(&["--model", "claude-test", "config", "show"])
            .env("GPTERMINAL_EFFORT", "low"),
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);

    let shown = run.stdout;
    assert!(
        shown.starts_with("ok anthropic is configured, model claude-test\n"),
        "{shown}"
    );
    let row = |name: &str| -> Vec<&str> {
        shown
            .lines()
            .find(|line| line.trim_end() == name || line.starts_with(&format!("{name}  ")))
            .unwrap_or_else(|| panic!("no row for {name} in:\n{shown}"))
            .split("  ")
            .filter(|cell| !cell.is_empty())
            .map(str::trim)
            .collect()
    };
    assert_eq!(row("setting"), ["setting", "value", "source"]);
    assert_eq!(row("provider"), ["provider", "anthropic", "config file"]);
    assert_eq!(row("model"), ["model", "claude-test", "command line"]);
    assert_eq!(
        row("effort"),
        ["effort", "low", "environment (GPTERMINAL_EFFORT)"]
    );
    assert_eq!(
        row("approval_mode"),
        ["approval_mode", "default", "default"]
    );
    assert_eq!(row("temperature"), ["temperature", "(unset)"]);
    assert_eq!(
        row("anthropic_api_key"),
        ["anthropic_api_key", "sk-a...klmn", "config file"]
    );
    assert_eq!(row("anthropic"), ["anthropic", "https://api.anthropic.com"]);
    assert_eq!(row("openclaw"), ["openclaw", "(not configured)"]);
    assert_eq!(
        row("live transcription"),
        ["live transcription", "wss://api.openai.com/v1/realtime"]
    );
    assert!(shown.contains("\nConfig file\n"));
    assert!(shown.trim_end().ends_with("config.yaml"), "{shown}");

    // The value 3.x would have read as zero is reported, not used.
    assert!(run.stderr.starts_with("! "), "{}", run.stderr);
    assert!(
        run.stderr.contains("temperature must be a number"),
        "{}",
        run.stderr
    );
    assert!(run.stderr.contains("(ignored)"));

    let bare = finish(
        sandbox
            .run(&["--model", "claude-test", "config"])
            .env("GPTERMINAL_EFFORT", "low"),
    );
    assert_eq!(bare.stdout, shown);

    // A write keeps the key this version does not know.
    finish(&mut sandbox.run(&["config", "set", "effort", "high"]));
    assert!(sandbox.read_config().contains("future_key: kept\n"));
}

#[test]
fn show_notes_a_temperature_that_is_configured_and_not_sent() {
    let sandbox = Sandbox::new();
    sandbox.write_config(
        "provider: anthropic\nanthropic_api_key: sk-ant-0123456789abcdefghijklmn\ntemperature: 0.7\n",
    );
    let ignored = finish(&mut sandbox.run(&["config", "show"]));
    assert_eq!(ignored.code, Some(0), "{}", ignored.stderr);
    assert_eq!(
        ignored.stderr,
        "- temperature 0.7 has no effect: anthropic takes none for the model claude-sonnet-5-5\n"
    );
    assert!(
        ignored.stdout.contains("\ntemperature "),
        "{}",
        ignored.stdout
    );

    // A model of a local server is sent what is configured.
    sandbox.write_config(
        "api_base_url: http://localhost:11434/v1\nmodel: llama3.2\ntemperature: 0.7\n",
    );
    let sent = finish(&mut sandbox.run(&["config", "show"]));
    assert_eq!(sent.code, Some(0), "{}", sent.stderr);
    assert_eq!(sent.stderr, "");

    // Without the setting there is nothing to note, whatever the provider.
    sandbox
        .write_config("provider: anthropic\nanthropic_api_key: sk-ant-0123456789abcdefghijklmn\n");
    let unset = finish(&mut sandbox.run(&["config", "show"]));
    assert_eq!(unset.stderr, "");
}

#[test]
fn setting_a_provider_warns_when_its_key_would_go_to_another_host() {
    let sandbox = Sandbox::new();
    finish(&mut sandbox.run(&[
        "config",
        "set",
        "api_base_url",
        "https://gateway.example/v1",
    ]));
    let run = finish(&mut sandbox.run(&["config", "set", "provider", "anthropic"]));
    assert_eq!(run.code, Some(0));
    assert_eq!(run.stdout, "ok saved provider = anthropic\n");
    assert!(
        run.stderr.starts_with(
            "! anthropic requests, with the Anthropic key, will go to https://gateway.example because api_base_url points there"
        ),
        "{}",
        run.stderr
    );

    let chosen = finish(&mut sandbox.run(&[
        "config",
        "set",
        "anthropic_base_url",
        "https://api.anthropic.com",
    ]));
    assert_eq!(chosen.stderr, "");
    let again = finish(&mut sandbox.run(&["config", "set-provider", "anthropic"]));
    assert_eq!(again.stderr, "");
}

#[test]
fn a_variable_that_outranks_the_saved_value_is_pointed_out() {
    let sandbox = Sandbox::new();
    let run = finish(
        sandbox
            .run(&["config", "set", "model", "saved-model"])
            .env("OPENAI_MODEL", "env-model"),
    );
    assert_eq!(run.stdout, "ok saved model = saved-model\n");
    assert_eq!(
        run.stderr,
        "! OPENAI_MODEL is set in the environment and takes precedence over the saved value\n"
    );
}

#[test]
fn usage_shows_the_month_and_refuses_both_breakdowns_at_once() {
    let sandbox = Sandbox::new();
    std::fs::create_dir_all(sandbox.config_dir()).expect("state directory");
    let month = {
        // The file must be for the current month to be shown; take the month
        // from a first run instead of computing local time here.
        let first = finish(&mut sandbox.run(&["config", "usage"]));
        assert_eq!(first.code, Some(0));
        first
            .stdout
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .expect("the month row")
            .to_string()
    };
    std::fs::write(
        sandbox.config_dir().join("usage.json"),
        format!(
            r#"{{"month":"{month}","total_cost":1.5,"input_tokens":1200,"output_tokens":340,"calls":7,"image_cost":0.25,"images_generated":2,"daily_costs":{{"{month}-01":0.5,"{month}-02":1.0}}}}"#
        ),
    )
    .expect("write usage");

    let summary = finish(&mut sandbox.run(&["config", "usage"]));
    assert_eq!(summary.code, Some(0), "{}", summary.stderr);
    let rows: Vec<(String, String)> = summary
        .stdout
        .lines()
        .filter_map(|line| line.split_once("  "))
        .map(|(key, value)| (key.trim().to_string(), value.trim().to_string()))
        .collect();
    let expected = [
        ("month", month.as_str()),
        ("calls", "7"),
        ("input tokens", "1200"),
        ("output tokens", "340"),
        ("images", "2"),
        ("chat cost", "$1.25"),
        ("image cost", "$0.25"),
        ("total cost", "$1.50"),
        ("budget", "unlimited"),
    ];
    assert_eq!(
        rows,
        expected.map(|(key, value)| (key.to_string(), value.to_string()))
    );

    let daily = finish(&mut sandbox.run(&["config", "usage", "--daily"]));
    assert_eq!(
        daily.stdout,
        format!("{month}-01  $0.50\n{month}-02  $1.00\n")
    );
    let weekly = finish(&mut sandbox.run(&["config", "usage", "--weekly"]));
    assert_eq!(weekly.code, Some(0));
    assert!(
        weekly.stdout.lines().all(|line| line.contains("-W")),
        "{}",
        weekly.stdout
    );
    assert!(!weekly.stdout.is_empty());

    finish(&mut sandbox.run(&["config", "set", "cost_limit", "10"]));
    let with_limit = finish(&mut sandbox.run(&["config", "usage"]));
    assert!(
        with_limit
            .stdout
            .lines()
            .any(|line| line.ends_with("$10.00 (15.0% used)")),
        "{}",
        with_limit.stdout
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn models_lists_what_the_endpoint_of_the_global_options_offers() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .and(header("authorization", format!("Bearer {OPENAI_KEY}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "object": "list",
            "data": [{"id": "local-large"}, {"id": "local-small"}],
        })))
        .expect(2)
        .mount(&server)
        .await;
    let base_url = format!("{}/v1", server.uri());

    let sandbox = Sandbox::new();
    // The global options alone carry the endpoint and the key: nothing is
    // configured in the file or the environment.
    let by_flags = sandbox.run(&[
        "--api-base-url",
        &base_url,
        "--api-key",
        OPENAI_KEY,
        "config",
        "models",
    ]);
    let run = run_blocking(by_flags).await;
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(run.stdout, "local-large\nlocal-small\n");
    assert_eq!(run.stderr, "");

    let mut by_environment = sandbox.run(&["config", "--list-models"]);
    by_environment
        .env("OPENAI_API_BASE_URL", &base_url)
        .env("OPENAI_API_KEY", OPENAI_KEY);
    let run = run_blocking(by_environment).await;
    assert_eq!(run.stdout, "local-large\nlocal-small\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_model_listing_is_an_error_with_a_next_step() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
            "error": {"message": "Incorrect API key provided", "code": "invalid_api_key"},
        })))
        .mount(&server)
        .await;
    let base_url = format!("{}/v1", server.uri());

    let sandbox = Sandbox::new();
    let run = run_blocking(sandbox.run(&[
        "--api-base-url",
        &base_url,
        "--api-key",
        OPENAI_KEY,
        "config",
        "models",
    ]))
    .await;
    assert_eq!(run.code, Some(1));
    assert_eq!(run.stdout, "");
    assert!(run.stderr.starts_with("Error: "), "{}", run.stderr);
    assert!(run.stderr.contains("401"), "{}", run.stderr);
    assert!(run.stderr.contains("\n  hint: "), "{}", run.stderr);
    assert!(!run.stderr.contains(OPENAI_KEY));
}

/// Runs the binary off the async threads, which the mock server needs.
async fn run_blocking(mut command: assert_cmd::Command) -> crate::support::Finished {
    tokio::task::spawn_blocking(move || finish(&mut command))
        .await
        .expect("the run does not panic")
}
