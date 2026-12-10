use std::fs;

use super::*;
use crate::env::MapEnv;

struct Fixture {
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new(yaml: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        if !yaml.is_empty() {
            fs::write(dir.path().join("config.yaml"), yaml).unwrap();
        }
        Fixture { dir }
    }

    fn paths(&self) -> Paths {
        Paths::at(self.dir.path())
    }

    fn load(&self, env: MapEnv) -> Result<Settings, SettingsError> {
        Settings::load(&self.paths(), &env, &Overrides::default())
    }
}

fn load(yaml: &str, env: MapEnv) -> Settings {
    Fixture::new(yaml).load(env).unwrap()
}

fn load_err(yaml: &str, env: MapEnv) -> SettingsError {
    Fixture::new(yaml).load(env).unwrap_err()
}

fn defaults() -> Settings {
    load("", MapEnv::new())
}

fn source_of(settings: &Settings, key: &str) -> Source {
    settings.entry(key).unwrap().source
}

#[test]
fn defaults_without_a_file_or_environment() {
    let s = defaults();
    assert_eq!(s.provider(), ProviderKind::OpenAi);
    assert_eq!(s.model(), "gpt-6.2-sol");
    assert_eq!(s.temperature(), None);
    assert_eq!(s.max_tokens(), None);
    assert_eq!(s.effort(), Effort::None);
    assert_eq!(s.approval_mode(), ApprovalMode::Default);
    assert_eq!(s.theme(), ThemeMode::Auto);
    assert_eq!(s.tui(), TuiMode::Auto);
    assert_eq!(s.max_tool_rounds(), 0);
    assert!(!s.auto_compact());
    assert_eq!(s.cost_limit(), 0.0);
    assert_eq!(s.warn_threshold(), 80.0);
    assert_eq!(s.api_base_url(), "https://api.openai.com/v1");
    assert_eq!(s.openai_api(), OpenAiApi::Auto);
    assert_eq!(s.image_model(), "gpt-image-2.6-flare");
    assert_eq!(s.image_size(), "1024x1024");
    assert_eq!(s.s2t_model(), "gpt-transcribe");
    assert_eq!(s.t2s_model(), "gpt-4o-mini-tts");
    assert_eq!(s.t2s_voice(), "marin");
    assert_eq!(s.realtime_model(), "gpt-live-transcribe");
    assert_eq!(s.command_timeout(), Some(Duration::from_secs(120)));
    assert!(s.mouse() && s.shell_guard());
    assert_eq!(s.shell_autofix(), ShellAutofix::Hint);
    assert!(s.redact_requests() && !s.exec_policy_relaxed());
    assert!(
        s.api_key().is_none() && s.anthropic_api_key().is_none() && s.gemini_api_key().is_none()
    );
    assert!(s.openclaw_url().is_none() && s.anthropic_base_url().is_none());
    assert!(
        s.mcp_servers().is_empty() && s.mcp_allowlist().is_empty() && s.model_prices().is_empty()
    );
    assert_eq!(s.hooks(), &Hooks::default());
    assert!(s.warnings().is_empty());
    assert!(
        s.entries()
            .iter()
            .all(|entry| entry.source == Source::Default)
    );
    assert_eq!(Settings::default(), s);
}

#[test]
fn the_default_model_follows_the_provider() {
    for (provider, model) in [
        ("openai", "gpt-6.2-sol"),
        ("anthropic", "claude-sonnet-5-5"),
        ("gemini", "gemini-4-hydrogen"),
        ("openclaw", "openclaw"),
    ] {
        let s = load(&format!("provider: {provider}\n"), MapEnv::new());
        assert_eq!(s.model(), model);
        assert_eq!(source_of(&s, "model"), Source::Default);
        assert_eq!(s.entry("model").unwrap().value.as_deref(), Some(model));
    }
    // A model that is set applies to whatever provider is selected.
    let s = load("provider: anthropic\nmodel: my-model\n", MapEnv::new());
    assert_eq!(s.model(), "my-model");
}

#[test]
fn layers_rank_flag_over_environment_over_file_over_default() {
    let fixture =
        Fixture::new("model: from-file\napi_base_url: http://file.example/v1\ntheme: dark\n");
    let env = MapEnv::new()
        .with("OPENAI_MODEL", "from-env")
        .with("OPENAI_API_BASE_URL", "http://env.example/v1");
    let overrides = Overrides {
        model: Some("from-flag".into()),
        ..Overrides::default()
    };
    let s = Settings::load(&fixture.paths(), &env, &overrides).unwrap();
    assert_eq!(
        (s.model(), source_of(&s, "model")),
        ("from-flag", Source::Flag)
    );
    assert_eq!(s.api_base_url(), "http://env.example/v1");
    assert_eq!(
        source_of(&s, "api_base_url"),
        Source::Env("OPENAI_API_BASE_URL")
    );
    assert_eq!(
        (s.theme(), source_of(&s, "theme")),
        (ThemeMode::Dark, Source::File)
    );
    assert_eq!(
        (s.effort(), source_of(&s, "effort")),
        (Effort::None, Source::Default)
    );

    let s = Settings::load(&fixture.paths(), &env, &Overrides::default()).unwrap();
    assert_eq!(
        (s.model(), source_of(&s, "model")),
        ("from-env", Source::Env("OPENAI_MODEL"))
    );
    let s = fixture.load(MapEnv::new()).unwrap();
    assert_eq!(
        (s.model(), source_of(&s, "model")),
        ("from-file", Source::File)
    );
}

#[test]
fn all_four_global_options_override() {
    let fixture = Fixture::new("provider: openai\napi_key: sk-file\n");
    let overrides = Overrides {
        provider: Some("Gemini".into()),
        model: Some(" flag-model ".into()),
        api_key: Some(Secret::new("sk-flag")),
        api_base_url: Some("http://localhost:11434/v1".into()),
    };
    let s = Settings::load(&fixture.paths(), &MapEnv::new(), &overrides).unwrap();
    assert_eq!(s.provider(), ProviderKind::Gemini);
    assert_eq!(s.model(), "flag-model");
    assert_eq!(s.api_key().map(Secret::expose), Some("sk-flag"));
    assert_eq!(s.api_base_url(), "http://localhost:11434/v1");

    let bad = Overrides {
        api_base_url: Some("localhost:11434".into()),
        ..Overrides::default()
    };
    let error = Settings::load(&fixture.paths(), &MapEnv::new(), &bad).unwrap_err();
    assert_eq!(
        error.to_string(),
        "--api-base-url: api_base_url must be a URL starting with http:// or https://"
    );
}

#[test]
fn every_documented_environment_variable_is_read() {
    let env = MapEnv::new()
        .with("GPTERMINAL_PROVIDER", "anthropic")
        .with("OPENAI_MODEL", "env-model")
        .with("OPENAI_API_BASE_URL", "http://env.example/v1")
        .with("OPENAI_API_KEY", "sk-env-openai")
        .with("ANTHROPIC_API_KEY", "sk-ant-env")
        .with("GEMINI_API_KEY", "gem-env")
        .with("ANTHROPIC_BASE_URL", "https://anthropic.gw.example")
        .with("GEMINI_BASE_URL", "https://gemini.gw.example")
        .with("OPENCLAW_URL", "ws://claw.example:18789")
        .with("OPENCLAW_TOKEN", "claw-token")
        .with("OPENCLAW_AGENT", "main")
        .with("OPENCLAW_PASSWORD", "claw-pass")
        .with("GPTERMINAL_APPROVAL_MODE", "yolo")
        .with("GPTERMINAL_EFFORT", "HIGH")
        .with("GPTERMINAL_THEME", "light")
        .with("GPTERMINAL_TUI", "off")
        .with("GPTERMINAL_MAX_TOOL_ROUNDS", "50")
        .with("GPTERMINAL_MCP_ALLOWLIST", "npx, /usr/bin/uvx")
        .with("ANTHROPIC_AUTH_TOKEN", "bearer-env");
    let s = load("", env);
    assert_eq!(s.provider(), ProviderKind::Anthropic);
    assert_eq!(s.model(), "env-model");
    assert_eq!(s.api_base_url(), "http://env.example/v1");
    assert_eq!(s.api_key().map(Secret::expose), Some("sk-env-openai"));
    assert_eq!(
        s.anthropic_api_key().map(Secret::expose),
        Some("sk-ant-env")
    );
    assert_eq!(s.gemini_api_key().map(Secret::expose), Some("gem-env"));
    assert_eq!(s.anthropic_base_url(), Some("https://anthropic.gw.example"));
    assert_eq!(s.gemini_base_url(), Some("https://gemini.gw.example"));
    assert_eq!(s.openclaw_url(), Some("ws://claw.example:18789"));
    assert_eq!(s.openclaw_token().map(Secret::expose), Some("claw-token"));
    assert_eq!(s.openclaw_agent(), Some("main"));
    assert_eq!(s.openclaw_password().map(Secret::expose), Some("claw-pass"));
    assert_eq!(s.approval_mode(), ApprovalMode::Yolo);
    assert_eq!(s.effort(), Effort::High);
    assert_eq!(s.theme(), ThemeMode::Light);
    assert_eq!(s.tui(), TuiMode::Off);
    assert_eq!(s.max_tool_rounds(), 50);
    assert_eq!(s.mcp_allowlist(), ["npx", "/usr/bin/uvx"]);
    assert_eq!(
        s.anthropic_auth_token().map(Secret::expose),
        Some("bearer-env")
    );
    assert!(s.warnings().is_empty());
}

#[test]
fn the_neutral_model_variable_wins_over_the_openai_one() {
    let env = MapEnv::new()
        .with("OPENAI_MODEL", "old-name")
        .with("GPTERMINAL_MODEL", "new-name");
    let s = load("", env);
    assert_eq!(s.model(), "new-name");
    assert_eq!(source_of(&s, "model"), Source::Env("GPTERMINAL_MODEL"));
}

#[test]
fn an_empty_environment_value_is_unset() {
    let env = MapEnv::new()
        .with("OPENAI_MODEL", "")
        .with("OPENAI_API_KEY", "");
    let s = load("model: from-file\n", env);
    assert_eq!(s.model(), "from-file");
    assert!(s.api_key().is_none());
}

#[test]
fn files_written_for_3x_are_read_leniently() {
    let s = load(
        "MODEL: 4\nmax_tokens: \"4096\"\ntemperature: \"0.2\"\ntui: on\nauto_compact: \"true\"\ncost_limit: 10\nEffort: HIGH\n",
        MapEnv::new(),
    );
    assert_eq!(s.model(), "4");
    assert_eq!(s.max_tokens(), Some(4096));
    assert_eq!(s.temperature(), Some(0.2));
    assert_eq!(s.tui(), TuiMode::On);
    assert!(s.auto_compact());
    assert_eq!(s.cost_limit(), 10.0);
    assert_eq!(s.effort(), Effort::High);
    assert!(s.warnings().is_empty(), "{:?}", s.warnings());

    // A YAML 1.1 writer stores a bare on/off as a boolean.
    assert_eq!(load("tui: true\n", MapEnv::new()).tui(), TuiMode::On);
    assert_eq!(load("tui: false\n", MapEnv::new()).tui(), TuiMode::Off);
    assert_eq!(
        load("shell_autofix: false\n", MapEnv::new()).shell_autofix(),
        ShellAutofix::Off
    );
    assert_eq!(
        load("shell_autofix: off\n", MapEnv::new()).shell_autofix(),
        ShellAutofix::Off
    );
    // An empty key is the same as an absent one.
    assert_eq!(
        load("model:\ntheme: \"\"\n", MapEnv::new()).model(),
        "gpt-6.2-sol"
    );
}

#[test]
fn the_3x_default_temperature_in_an_old_file_still_loads() {
    let s = load("temperature: 0.7\nmax_tokens: 8192\n", MapEnv::new());
    assert_eq!(s.temperature(), Some(0.7));
    assert_eq!(s.max_tokens(), Some(8192));
}

#[test]
fn an_invalid_endpoint_is_an_error_and_never_replaced_by_the_vendor_endpoint() {
    // 3.x failed every request on such a value. Falling back to the default
    // would send the key and the conversation to api.openai.com instead of
    // the local server the user meant.
    for key in [
        "api_base_url",
        "s2t_base_url",
        "t2s_base_url",
        "image_base_url",
        "realtime_url",
        "openclaw_url",
        "anthropic_base_url",
        "gemini_base_url",
    ] {
        let fixture = Fixture::new(&format!("api_key: sk-private\n{key}: localhost:8080/v1\n"));
        match fixture.load(MapEnv::new()).unwrap_err() {
            SettingsError::Invalid {
                key: found, origin, ..
            } => {
                assert_eq!(found, key);
                assert_eq!(origin, Origin::File(fixture.paths().config_file()));
            }
            other => panic!("{key}: unexpected error {other:?}"),
        }
    }

    let error = load_err(
        "",
        MapEnv::new()
            .with("OPENAI_API_BASE_URL", "localhost:8080/v1")
            .with("OPENAI_API_KEY", "sk-private"),
    );
    assert_eq!(
        error.to_string(),
        "OPENAI_API_BASE_URL: api_base_url must be a URL starting with http:// or https://"
    );
    assert_eq!(
        error.hint().as_deref(),
        Some("unset OPENAI_API_BASE_URL or give it a valid value")
    );

    let overrides = Overrides {
        api_base_url: Some("notaurl".into()),
        ..Overrides::default()
    };
    let error = Settings::load(&Fixture::new("").paths(), &MapEnv::new(), &overrides).unwrap_err();
    assert!(matches!(
        error,
        SettingsError::Invalid {
            key: "api_base_url",
            origin: Origin::Flag("api-base-url"),
            ..
        }
    ));
}

#[test]
fn a_zero_in_the_tool_round_variable_leaves_the_decision_to_the_file() {
    let file = "max_tool_rounds: 50\n";
    let rounds = |value: &str| {
        let s = load(
            file,
            MapEnv::new().with("GPTERMINAL_MAX_TOOL_ROUNDS", value),
        );
        (s.max_tool_rounds(), source_of(&s, "max_tool_rounds"))
    };
    assert_eq!(rounds("0"), (50, Source::File));
    assert_eq!(rounds("nonsense"), (50, Source::File));
    assert_eq!(rounds("7"), (7, Source::Env("GPTERMINAL_MAX_TOOL_ROUNDS")));
    let s = load("", MapEnv::new().with("GPTERMINAL_MAX_TOOL_ROUNDS", "0"));
    assert_eq!(s.max_tool_rounds(), 0);
    assert_eq!(source_of(&s, "max_tool_rounds"), Source::Default);
}

#[test]
fn bad_values_of_3x_keys_are_skipped_with_a_warning() {
    let fixture = Fixture::new(
        "effort: bogus\ntemperature: hot\ncost_limit: .nan\nmax_tokens: -5\ntheme: [a, b]\napproval_mode: low\n",
    );
    let s = fixture.load(MapEnv::new()).unwrap();
    assert_eq!(s.effort(), Effort::None);
    assert_eq!(s.temperature(), None);
    assert_eq!(s.cost_limit(), 0.0);
    assert_eq!(s.max_tokens(), None);
    assert_eq!(s.theme(), ThemeMode::Auto);
    assert_eq!(s.approval_mode(), ApprovalMode::Default);
    assert_eq!(source_of(&s, "effort"), Source::Default);

    let file = Origin::File(fixture.paths().config_file());
    let warnings: Vec<(&str, &str)> = s
        .warnings()
        .iter()
        .map(|w| {
            assert_eq!(w.origin, file);
            (w.key.as_str(), w.message.as_str())
        })
        .collect();
    assert_eq!(
        warnings,
        [
            ("temperature", "temperature must be a number"),
            ("max_tokens", "max_tokens must be 1 or greater"),
            (
                "effort",
                "effort must be one of: none, minimal, low, medium, high, max"
            ),
            (
                "approval_mode",
                "approval_mode must be one of: plan, default, auto-edit, yolo"
            ),
            ("theme", "theme must be a single value"),
            ("cost_limit", "cost_limit must be a number"),
        ]
    );
    assert!(
        s.warnings()[0]
            .to_string()
            .ends_with("config.yaml: temperature must be a number (ignored)")
    );
}

#[test]
fn a_bad_environment_value_of_a_3x_key_falls_back_to_the_file() {
    let env = MapEnv::new()
        .with("GPTERMINAL_EFFORT", "bogus")
        .with("GPTERMINAL_MAX_TOOL_ROUNDS", "many");
    let s = load("effort: low\n", env);
    assert_eq!(
        (s.effort(), source_of(&s, "effort")),
        (Effort::Low, Source::File)
    );
    assert_eq!(s.max_tool_rounds(), 0);
    let origins: Vec<_> = s.warnings().iter().map(|w| w.origin.clone()).collect();
    assert_eq!(
        origins,
        [
            Origin::Env("GPTERMINAL_EFFORT"),
            Origin::Env("GPTERMINAL_MAX_TOOL_ROUNDS")
        ]
    );
}

#[test]
fn an_unknown_provider_is_an_error_wherever_it_comes_from() {
    let error = load_err("provider: claude\n", MapEnv::new());
    assert!(
        error
            .to_string()
            .ends_with("config.yaml: provider must be one of: openai, anthropic, gemini, openclaw"),
        "{error}"
    );
    assert_eq!(
        error.hint().unwrap(),
        "run `gpterminal config set provider <value>` or `gpterminal config unset provider`"
    );

    let error = load_err("", MapEnv::new().with("GPTERMINAL_PROVIDER", "claude"));
    assert_eq!(
        error.to_string(),
        "GPTERMINAL_PROVIDER: provider must be one of: openai, anthropic, gemini, openclaw"
    );
    assert_eq!(
        error.hint().unwrap(),
        "unset GPTERMINAL_PROVIDER or give it a valid value"
    );

    let fixture = Fixture::new("");
    let overrides = Overrides {
        provider: Some("claude".into()),
        ..Overrides::default()
    };
    let error = Settings::load(&fixture.paths(), &MapEnv::new(), &overrides).unwrap_err();
    assert!(
        error
            .to_string()
            .starts_with("--provider: provider must be one of")
    );
}

#[test]
fn leaving_out_drops_only_the_offending_file_values_and_variables() {
    let fixture =
        Fixture::new("provider: claude\nmodel: kept\ncommand_timeout: soon\nmax_tokens: 77\n");
    let env = MapEnv::new()
        .with("OPENAI_API_BASE_URL", "notaurl")
        .with("GPTERMINAL_EFFORT", "high");
    let (settings, problem) =
        Settings::load_leaving_out(&fixture.paths(), &env, &Overrides::default()).unwrap();
    // The first problem is the one reported; every offending value is out.
    let problem = problem.expect("a problem");
    assert!(matches!(
        problem,
        SettingsError::Invalid {
            key: "provider",
            origin: Origin::File(_),
            ..
        }
    ));
    assert_eq!(settings.provider(), ProviderKind::OpenAi);
    assert_eq!(settings.api_base_url(), OPENAI_BASE_URL);
    assert_eq!(settings.command_timeout(), Some(Duration::from_secs(120)));
    assert_eq!(settings.model(), "kept");
    assert_eq!(settings.max_tokens(), Some(77));
    assert_eq!(settings.effort(), Effort::High);

    let (settings, problem) = Settings::load_leaving_out(
        &Fixture::new("model: kept\n").paths(),
        &MapEnv::new().with("GPTERMINAL_PROVIDER", "claude"),
        &Overrides::default(),
    )
    .unwrap();
    assert_eq!(
        problem.expect("the variable").to_string(),
        "GPTERMINAL_PROVIDER: provider must be one of: openai, anthropic, gemini, openclaw"
    );
    assert_eq!(settings.provider(), ProviderKind::OpenAi);
    assert_eq!(settings.model(), "kept");
}

#[test]
fn leaving_out_keeps_an_unparsable_file_as_the_problem_and_a_bad_option_as_an_error() {
    let fixture = Fixture::new("model: [unclosed\n");
    let (settings, problem) = Settings::load_leaving_out(
        &fixture.paths(),
        &MapEnv::new().with("GPTERMINAL_MODEL", "from-env"),
        &Overrides::default(),
    )
    .unwrap();
    assert!(matches!(problem, Some(SettingsError::Parse { .. })));
    assert_eq!(settings.model(), "from-env");

    let overrides = Overrides {
        provider: Some("claude".into()),
        ..Overrides::default()
    };
    let error =
        Settings::load_leaving_out(&fixture.paths(), &MapEnv::new(), &overrides).unwrap_err();
    assert!(error.to_string().starts_with("--provider: "), "{error}");

    let (settings, problem) = Settings::load_leaving_out(
        &Fixture::new("model: m\n").paths(),
        &MapEnv::new(),
        &Overrides::default(),
    )
    .unwrap();
    assert!(problem.is_none());
    assert_eq!(settings.model(), "m");
}

#[test]
fn bad_values_of_keys_new_in_4_are_errors() {
    for yaml in [
        "openai_api: grpc\n",
        "command_timeout: soon\n",
        "command_timeout: -1\n",
        "shell_autofix: always\n",
        "mouse: sometimes\n",
        "anthropic_base_url: gateway\n",
        "mcp_allowlist: {a: b}\n",
        "model_prices: cheap\n",
        "model_prices:\n  my-model: {input: 1}\n",
        "model_prices:\n  my-model: {input: 1, output: free}\n",
        "model_prices:\n  my-model: {input: -1, output: 2}\n",
    ] {
        let error = load_err(yaml, MapEnv::new());
        assert!(
            matches!(
                error,
                SettingsError::Invalid {
                    origin: Origin::File(_),
                    ..
                }
            ),
            "{yaml:?} gave {error:?}"
        );
    }
}

#[test]
fn a_file_that_does_not_parse_is_an_error_with_its_line() {
    let fixture = Fixture::new("model: ok\napi_key: [unclosed\n");
    match fixture.load(MapEnv::new()).unwrap_err() {
        SettingsError::Parse { path, line, .. } => {
            assert_eq!(path, fixture.paths().config_file());
            assert!(line.is_some());
        }
        other => panic!("unexpected error {other:?}"),
    }
}

#[test]
fn mcp_servers_keep_the_case_of_names_and_variables() {
    let s = load(
        "\
mcp_servers:
  GitHub:
    command: npx
    args: [\"-y\", \"@modelcontextprotocol/server-github\", 8080]
    env:
      GITHUB_TOKEN: ghp_EXAMPLE
      Port: 8080
    timeout: 30
  files:
    command: mcp-files
",
        MapEnv::new(),
    );
    assert!(s.warnings().is_empty(), "{:?}", s.warnings());
    let github = &s.mcp_servers()["GitHub"];
    assert_eq!(github.command, "npx");
    assert_eq!(
        github.args,
        ["-y", "@modelcontextprotocol/server-github", "8080"]
    );
    assert_eq!(github.env["GITHUB_TOKEN"], "ghp_EXAMPLE");
    assert_eq!(github.env["Port"], "8080");
    assert_eq!(github.timeout, Some(Duration::from_secs(30)));
    let files = &s.mcp_servers()["files"];
    assert!(files.args.is_empty() && files.env.is_empty() && files.timeout.is_none());
    assert_eq!(
        s.entry("mcp_servers").unwrap().value.as_deref(),
        Some("GitHub, files")
    );
}

#[test]
fn malformed_mcp_servers_and_hooks_are_reported_with_their_path() {
    let s = load(
        "\
mcp_servers:
  good: {command: ok}
  no_command: {args: [x]}
  bad_args: {command: x, args: -y pkg}
  bad_env: {command: x, env: [a]}
  bad_timeout: {command: x, timeout: never}
  scalar: just-text
hooks:
  pre_command:
    - command: \"echo $GPT_COMMAND\"
    - echo no-mapping
    - command: 42
  post_command:
    - command: echo done
  pre_tool: nope
  on_exit:
    - command: x
",
        MapEnv::new(),
    );
    // As in 3.x only a server without a command is dropped. The others
    // start, without the part that could not be read.
    assert_eq!(
        s.mcp_servers().keys().collect::<Vec<_>>(),
        ["bad_args", "bad_env", "bad_timeout", "good"]
    );
    assert!(s.mcp_servers()["bad_args"].args.is_empty());
    assert!(s.mcp_servers()["bad_env"].env.is_empty());
    assert_eq!(s.mcp_servers()["bad_timeout"].timeout, None);
    assert_eq!(s.hooks().pre_command, ["echo $GPT_COMMAND"]);
    assert_eq!(s.hooks().post_command, ["echo done"]);
    assert!(s.hooks().pre_tool.is_empty() && s.hooks().post_tool.is_empty());
    let keys: Vec<&str> = s.warnings().iter().map(|w| w.key.as_str()).collect();
    assert_eq!(
        keys,
        [
            "mcp_servers.no_command",
            "mcp_servers.bad_args",
            "mcp_servers.bad_env",
            "mcp_servers.bad_timeout",
            "mcp_servers.scalar",
            "hooks.pre_command[1]",
            "hooks.pre_command[2]",
            "hooks.pre_tool",
            "hooks.on_exit",
        ]
    );
    assert_eq!(
        s.warnings()[0].message,
        "mcp_servers.no_command: `command` is missing"
    );
    assert_eq!(
        s.warnings()[1].message,
        "mcp_servers.bad_args: `args` is not a list of values; the server starts without arguments"
    );
    assert_eq!(
        s.entry("hooks").unwrap().value.as_deref(),
        Some("pre_command: 1, post_command: 1")
    );
}

#[test]
fn mcp_environment_values_are_read_as_3x_printed_them() {
    let s = load(
        "mcp_servers:\n  gh:\n    command: npx\n    env:\n      PORT: 8080\n      DEBUG: true\n      EMPTY:\n      NESTED: [a]\n",
        MapEnv::new(),
    );
    let env = &s.mcp_servers()["gh"].env;
    let pairs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    assert_eq!(pairs, [("DEBUG", "true"), ("EMPTY", ""), ("PORT", "8080")]);
    let messages: Vec<&str> = s.warnings().iter().map(|w| w.message.as_str()).collect();
    assert_eq!(
        messages,
        ["mcp_servers.gh: `env.NESTED` is not a single value"]
    );
}

#[test]
fn keys_inside_servers_and_hooks_match_without_regard_to_case() {
    // 3.x lower-cased every key of the file, nested ones included.
    let s = load(
        "MCP_Servers:\n  GitHub:\n    Command: npx\n    Args: [-y, pkg]\n    ENV:\n      GitHub_Token: abc\n    Timeout: 30\nHooks:\n  Pre_Command:\n    - Command: echo hi\n",
        MapEnv::new(),
    );
    assert_eq!(s.warnings(), []);
    let server = &s.mcp_servers()["GitHub"];
    assert_eq!(server.command, "npx");
    assert_eq!(server.args, ["-y", "pkg"]);
    assert_eq!(
        server.env["GitHub_Token"], "abc",
        "variable names keep their case"
    );
    assert_eq!(server.timeout, Some(Duration::from_secs(30)));
    assert_eq!(s.hooks().pre_command, ["echo hi"]);
}

#[test]
fn merge_keys_are_applied_as_3x_applied_them() {
    let fixture = Fixture::new(
        "mcp_servers:\n  base: &b\n    command: npx\n    env: {TOKEN: x}\n  two:\n    <<: *b\n    args: [-y, pkg]\n",
    );
    let s = fixture.load(MapEnv::new()).unwrap();
    assert_eq!(s.warnings(), []);
    let two = &s.mcp_servers()["two"];
    assert_eq!(two.command, "npx");
    assert_eq!(two.args, ["-y", "pkg"]);
    assert_eq!(two.env["TOKEN"], "x");

    // A rewrite stores the merged entry, which reads the same afterwards.
    SettingsStore::new(&fixture.paths())
        .set("model", "m")
        .unwrap();
    let again = fixture.load(MapEnv::new()).unwrap();
    assert_eq!(again.mcp_servers(), s.mcp_servers());
    assert!(
        !fs::read_to_string(fixture.paths().config_file())
            .unwrap()
            .contains("<<")
    );
}

#[test]
fn model_prices_are_read_per_million_tokens() {
    let s = load(
        "model_prices:\n  local-llm: {input: 0, output: 0}\n  my-model:\n    input: 1.5\n    output: \"6\"\n    cached_input: 0.15\n    cache_write: 1.875\n",
        MapEnv::new(),
    );
    assert_eq!(
        s.model_prices()["my-model"],
        ModelPrice {
            input: 1.5,
            output: 6.0,
            cached_input: Some(0.15),
            cache_write: Some(1.875),
        }
    );
    assert_eq!(s.model_prices()["local-llm"].cached_input, None);
    assert_eq!(source_of(&s, "model_prices"), Source::File);
}

#[test]
fn the_allowlist_joins_the_file_and_the_environment() {
    let s = load("mcp_allowlist: [npx, uvx]\n", MapEnv::new());
    assert_eq!(s.mcp_allowlist(), ["npx", "uvx"]);
    assert_eq!(source_of(&s, "mcp_allowlist"), Source::File);

    let env = MapEnv::new().with("GPTERMINAL_MCP_ALLOWLIST", "uvx, node");
    let s = load("mcp_allowlist: npx, uvx\n", env);
    assert_eq!(s.mcp_allowlist(), ["npx", "uvx", "node"]);
    assert_eq!(
        s.entry("mcp_allowlist").unwrap().value.as_deref(),
        Some("npx, uvx, node")
    );
    assert_eq!(defaults().entry("mcp_allowlist").unwrap().value, None);
}

#[test]
fn the_two_switches_take_exactly_the_3x_spellings() {
    for off in ["0", "false", "off", "no"] {
        let s = load(
            "",
            MapEnv::new()
                .with(REDACT_VAR, off)
                .with(EXEC_POLICY_VAR, off),
        );
        assert!(!s.redact_requests() && s.exec_policy_relaxed(), "{off}");
    }
    for on in ["1", "FALSE", "Off", " 0", "", "yes"] {
        let s = load(
            "",
            MapEnv::new().with(REDACT_VAR, on).with(EXEC_POLICY_VAR, on),
        );
        assert!(s.redact_requests() && !s.exec_policy_relaxed(), "{on:?}");
    }
}

#[test]
fn endpoints_per_provider() {
    let s = defaults();
    assert_eq!(
        s.base_url(ProviderKind::OpenAi).unwrap(),
        "https://api.openai.com/v1"
    );
    assert_eq!(
        s.base_url(ProviderKind::Anthropic).unwrap(),
        "https://api.anthropic.com"
    );
    assert_eq!(
        s.base_url(ProviderKind::Gemini).unwrap(),
        "https://generativelanguage.googleapis.com"
    );
    assert_eq!(s.base_url(ProviderKind::OpenClaw), None);
    for provider in [
        ProviderKind::OpenAi,
        ProviderKind::Anthropic,
        ProviderKind::Gemini,
    ] {
        assert!(s.uses_vendor_endpoint(provider));
    }

    let s = load(
        "api_base_url: http://localhost:11434/v1/\ngemini_base_url: https://gemini.gw.example/\nopenclaw_url: ws://claw:18789\n",
        MapEnv::new(),
    );
    assert_eq!(
        s.base_url(ProviderKind::OpenAi).unwrap(),
        "http://localhost:11434/v1"
    );
    assert_eq!(
        s.base_url(ProviderKind::Gemini).unwrap(),
        "https://gemini.gw.example"
    );
    assert_eq!(
        s.base_url(ProviderKind::OpenClaw).unwrap(),
        "ws://claw:18789"
    );
    assert!(!s.uses_vendor_endpoint(ProviderKind::OpenAi));
    assert!(!s.uses_vendor_endpoint(ProviderKind::OpenClaw));
}

#[test]
fn anthropic_endpoint_rule() {
    let anthropic = |yaml: &str| {
        load(yaml, MapEnv::new())
            .base_url(ProviderKind::Anthropic)
            .unwrap()
    };
    // Its own setting wins, with a trailing slash and one /v1 removed.
    assert_eq!(
        anthropic(
            "anthropic_base_url: https://gw.example/anthropic/v1/\napi_base_url: https://openrouter.ai/api/v1\n"
        ),
        "https://gw.example/anthropic"
    );
    // A gateway left in api_base_url by a 3.x setup keeps working.
    assert_eq!(
        anthropic("api_base_url: https://openrouter.ai/api/v1\n"),
        "https://openrouter.ai/api"
    );
    assert_eq!(
        anthropic("api_base_url: http://localhost:4000\n"),
        "http://localhost:4000"
    );
    // OpenAI's and Anthropic's own hosts in api_base_url never redirect it.
    for own in [
        "https://api.openai.com/v1",
        "https://api.openai.com/v1/",
        "https://API.OpenAI.com/v1",
        "https://api.anthropic.com/v1",
        "http://api.anthropic.com",
    ] {
        assert_eq!(
            anthropic(&format!("api_base_url: {own}\n")),
            "https://api.anthropic.com",
            "{own}"
        );
    }
}

#[test]
fn a_gemini_base_url_loses_the_version_it_was_given_with() {
    let gemini = |url: &str| {
        load(&format!("gemini_base_url: {url}\n"), MapEnv::new())
            .base_url(ProviderKind::Gemini)
            .unwrap()
    };
    // The provider appends /v1beta itself, to Google and to a gateway.
    assert_eq!(
        gemini("https://generativelanguage.googleapis.com/v1beta/"),
        "https://generativelanguage.googleapis.com"
    );
    assert_eq!(
        gemini("https://gw.example/google/v1beta"),
        "https://gw.example/google"
    );
    // /v1 is the API's other route at Google, and a gateway's own root
    // anywhere else.
    assert_eq!(
        gemini("https://generativelanguage.googleapis.com/v1"),
        "https://generativelanguage.googleapis.com"
    );
    assert_eq!(gemini("https://gw.example/v1"), "https://gw.example/v1");
    // Only the last segment is a version, and a query stays what it is.
    assert_eq!(
        gemini("https://gw.example/v1beta/proxy"),
        "https://gw.example/v1beta/proxy"
    );
    assert_eq!(
        gemini("https://gw.example/google/v1beta?tenant=v1beta"),
        "https://gw.example/google?tenant=v1beta"
    );
    assert!(
        load(
            "gemini_base_url: https://generativelanguage.googleapis.com/v1beta\n",
            MapEnv::new()
        )
        .uses_vendor_endpoint(ProviderKind::Gemini)
    );
}

#[test]
fn a_query_in_an_anthropic_base_url_is_not_taken_for_its_path() {
    let anthropic = |url: &str| {
        load(&format!("anthropic_base_url: {url}\n"), MapEnv::new())
            .base_url(ProviderKind::Anthropic)
            .unwrap()
    };
    assert_eq!(
        anthropic("https://gw.example/anthropic/v1?route=/v1"),
        "https://gw.example/anthropic?route=/v1"
    );
    assert_eq!(
        anthropic("https://gw.example/anthropic?route=/v1"),
        "https://gw.example/anthropic?route=/v1"
    );
}

#[test]
fn credentials_and_usability_are_judged_per_provider() {
    let s = defaults();
    for provider in ProviderKind::ALL {
        assert!(!s.has_credential(*provider));
        assert!(!s.is_usable(*provider), "{provider}");
    }

    // A local or gateway endpoint needs no key.
    let s = load("api_base_url: http://localhost:11434/v1\n", MapEnv::new());
    assert!(s.is_usable(ProviderKind::OpenAi));
    assert!(
        s.is_usable(ProviderKind::Anthropic),
        "the gateway rule applies to anthropic too"
    );
    assert!(!s.is_usable(ProviderKind::Gemini));

    let s = load("", MapEnv::new().with("ANTHROPIC_AUTH_TOKEN", "bearer"));
    assert!(s.has_credential(ProviderKind::Anthropic));
    assert!(s.is_usable(ProviderKind::Anthropic));
    assert_eq!(s.anthropic_api_key(), None);

    let s = load("openclaw_token: tok\n", MapEnv::new());
    assert!(
        !s.is_usable(ProviderKind::OpenClaw),
        "a gateway URL is required"
    );
    let s = load(
        "openclaw_url: ws://claw:18789\nopenclaw_password: pw\n",
        MapEnv::new(),
    );
    assert!(s.has_credential(ProviderKind::OpenClaw));
    assert!(s.is_usable(ProviderKind::OpenClaw));
    // Token and password travel in different fields of the handshake.
    assert_eq!(s.openclaw_token(), None);
    assert_eq!(s.openclaw_password().map(Secret::expose), Some("pw"));
}

#[test]
fn the_anthropic_key_and_bearer_token_are_both_available_when_both_are_set() {
    // 3.x could not start Anthropic without a key and its SDK sent the
    // bearer token as well: a gateway that checks the token must keep
    // getting it.
    let s = load(
        "anthropic_api_key: dummy\napi_base_url: https://gw.example\n",
        MapEnv::new().with("ANTHROPIC_AUTH_TOKEN", "bearer-tok"),
    );
    assert_eq!(s.anthropic_api_key().map(Secret::expose), Some("dummy"));
    assert_eq!(
        s.anthropic_auth_token().map(Secret::expose),
        Some("bearer-tok")
    );
    assert!(s.has_credential(ProviderKind::Anthropic));
    let next = s.with_model("claude-opus-5");
    assert_eq!(
        next.anthropic_auth_token().map(Secret::expose),
        Some("bearer-tok"),
        "the token is not a file value and must survive a session change"
    );
}

#[test]
fn media_endpoints_default_to_the_api_base_url() {
    let s = load(
        "api_base_url: http://localhost:11434/v1/\nt2s_base_url: https://tts.example/v1\n",
        MapEnv::new(),
    );
    assert_eq!(s.image_endpoint(), "http://localhost:11434/v1");
    assert_eq!(s.s2t_endpoint(), "http://localhost:11434/v1");
    assert_eq!(s.t2s_endpoint(), "https://tts.example/v1");
    assert_eq!(s.realtime_endpoint(), "ws://localhost:11434/v1/realtime");

    assert_eq!(
        defaults().realtime_endpoint(),
        "wss://api.openai.com/v1/realtime"
    );
    let s = load(
        "api_base_url: https://gw.example/v1/realtime\n",
        MapEnv::new(),
    );
    assert_eq!(s.realtime_endpoint(), "wss://gw.example/v1/realtime");
    let s = load("realtime_url: wss://live.example/socket\n", MapEnv::new());
    assert_eq!(s.realtime_endpoint(), "wss://live.example/socket");
}

#[test]
fn speech_over_the_realtime_api_goes_where_speech_goes() {
    assert_eq!(
        defaults().t2s_realtime_endpoint(),
        "wss://api.openai.com/v1/realtime"
    );
    // The same rule as for live transcription, applied to the speech base.
    let s = load(
        "api_base_url: http://localhost:11434/v1\nt2s_base_url: https://tts.example/v1/\nrealtime_url: wss://live.example/socket\n",
        MapEnv::new(),
    );
    assert_eq!(s.t2s_realtime_endpoint(), "wss://tts.example/v1/realtime");
    let s = load(
        "t2s_base_url: http://localhost:8880/v1/realtime\n",
        MapEnv::new(),
    );
    assert_eq!(s.t2s_realtime_endpoint(), "ws://localhost:8880/v1/realtime");
    let s = load("api_base_url: http://localhost:11434/v1\n", MapEnv::new());
    assert_eq!(
        s.t2s_realtime_endpoint(),
        "ws://localhost:11434/v1/realtime"
    );
}

#[test]
fn each_feature_knows_whether_its_endpoint_is_the_vendor_s() {
    let s = defaults();
    for kind in [
        s.endpoint_kind(ProviderKind::OpenAi),
        s.endpoint_kind(ProviderKind::Anthropic),
        s.endpoint_kind(ProviderKind::Gemini),
        s.image_endpoint_kind(),
        s.s2t_endpoint_kind(),
        s.t2s_endpoint_kind(),
        s.realtime_endpoint_kind(),
    ] {
        assert_eq!(kind, EndpointKind::Vendor);
    }
    assert_eq!(s.endpoint_kind(ProviderKind::OpenClaw), EndpointKind::Other);

    // Each feature is judged by the address it really uses.
    let s = load(
        "api_base_url: http://localhost:11434/v1\nimage_base_url: https://API.OpenAI.com/v1\nt2s_base_url: https://tts.example/v1\n",
        MapEnv::new(),
    );
    assert_eq!(s.endpoint_kind(ProviderKind::OpenAi), EndpointKind::Other);
    assert_eq!(s.image_endpoint_kind(), EndpointKind::Vendor);
    assert_eq!(s.s2t_endpoint_kind(), EndpointKind::Other);
    assert_eq!(s.t2s_endpoint_kind(), EndpointKind::Other);
    assert_eq!(s.realtime_endpoint_kind(), EndpointKind::Other);

    let s = load("realtime_url: wss://live.example/socket\n", MapEnv::new());
    assert_eq!(s.realtime_endpoint_kind(), EndpointKind::Other);
    assert_eq!(s.s2t_endpoint_kind(), EndpointKind::Vendor);
    // A host that only resembles the vendor's is not the vendor.
    let s = load(
        "s2t_base_url: https://api.openai.com.example/v1\n",
        MapEnv::new(),
    );
    assert!(!s.s2t_endpoint_kind().is_vendor());
}

#[test]
fn session_changes_produce_a_new_snapshot() {
    let base = load(
        "provider: openai\neffort: low\n",
        MapEnv::new().with("ANTHROPIC_AUTH_TOKEN", "bearer"),
    );

    let changed = base.with_model("  other-model ");
    assert_eq!(changed.model(), "other-model");
    assert_eq!(source_of(&changed, "model"), Source::Session);
    assert_eq!(
        base.model(),
        "gpt-6.2-sol",
        "the original snapshot is untouched"
    );
    assert_eq!(
        base.with_model("  "),
        base,
        "an empty model changes nothing"
    );

    let changed = base.with_effort(Effort::Max);
    assert_eq!(
        (changed.effort(), base.effort()),
        (Effort::Max, Effort::Low)
    );
    assert_eq!(source_of(&changed, "effort"), Source::Session);

    // The default model follows the provider; a chosen model does not.
    let switched = base.with_provider(ProviderKind::Anthropic);
    assert_eq!(
        (switched.provider(), switched.model()),
        (ProviderKind::Anthropic, "claude-sonnet-5-5")
    );
    let switched = base
        .with_model("pinned")
        .with_provider(ProviderKind::Gemini);
    assert_eq!(switched.model(), "pinned");

    // Everything that is not part of the change is carried over.
    assert_eq!(switched.anthropic_auth_token(), base.anthropic_auth_token());
    assert_eq!(switched.effort(), Effort::Low);
}

#[test]
fn environment_overrides_and_session_values_are_never_written() {
    let fixture = Fixture::new("theme: dark\n");
    let env = MapEnv::new()
        .with("OPENAI_API_KEY", "sk-env-secret-value")
        .with("OPENAI_MODEL", "env-model")
        .with("GPTERMINAL_EFFORT", "high");
    let overrides = Overrides {
        api_key: Some(Secret::new("sk-flag-secret-value")),
        api_base_url: Some("http://flag.example/v1".into()),
        ..Overrides::default()
    };
    let settings = Settings::load(&fixture.paths(), &env, &overrides).unwrap();
    let _session = settings.with_model("session-model");

    SettingsStore::new(&fixture.paths())
        .set("tui", "off")
        .unwrap();
    assert_eq!(
        fs::read_to_string(fixture.paths().config_file()).unwrap(),
        "theme: dark\ntui: off\n"
    );
}

#[test]
fn entries_list_every_key_in_registry_order_with_secrets_masked() {
    let s = load(
        "api_key: sk-0123456789abcdefghijklmnop\nopenclaw_token: short\nmodel: m\n",
        MapEnv::new().with("GEMINI_API_KEY", "AIzaSy-0123456789-abcdefghij"),
    );
    let entries = s.entries();
    let names: Vec<_> = entries.iter().map(|entry| entry.key.name).collect();
    let registry: Vec<_> = KEYS.iter().map(|key| key.name).collect();
    assert_eq!(names, registry);

    let value = |name: &str| s.entry(name).unwrap().value;
    assert_eq!(value("api_key").as_deref(), Some("sk-0...mnop"));
    assert_eq!(value("openclaw_token").as_deref(), Some("****"));
    assert_eq!(value("gemini_api_key").as_deref(), Some("AIza...ghij"));
    assert_eq!(
        source_of(&s, "gemini_api_key"),
        Source::Env("GEMINI_API_KEY")
    );
    assert_eq!(
        value("anthropic_api_key"),
        None,
        "an unset secret is unset, not a mask"
    );
    assert_eq!(value(" MODEL "), Some("m".into()));
    assert_eq!(value("warn_threshold").as_deref(), Some("80"));
    assert_eq!(value("temperature"), None);
    assert_eq!(value("hooks"), None);
    assert!(matches!(
        s.entry("nope"),
        Err(SettingsError::UnknownKey { .. })
    ));
}

#[test]
fn secrets_do_not_leak_through_formatting() {
    let secret = Secret::new("sk-0123456789abcdefghijklmnop");
    assert_eq!(format!("{secret:?}"), "Secret(****)");
    assert_eq!(secret.to_string(), "****", "Display shows nothing at all");
    assert_eq!(
        Secret::new("correct horse battery").to_string(),
        "****",
        "least of all eight characters of a password"
    );
    assert_eq!(secret.masked(), "sk-0...mnop");
    assert_eq!(
        Secret::new("0123456789012345678").masked(),
        "****",
        "19 characters"
    );
    assert_eq!(
        Secret::new("01234567890123456789").masked(),
        "0123...6789",
        "20 characters"
    );
    assert_eq!(Secret::new("").masked(), "****");
    assert_eq!(Secret::new("éééééééééééééééééééé").masked(), "éééé...éééé");

    let s = load(
        "api_key: sk-0123456789abcdefghijklmnop\nmcp_servers:\n  gh:\n    command: npx\n    env:\n      GITHUB_TOKEN: ghp_verysecretvalue\n",
        MapEnv::new().with("OPENCLAW_PASSWORD", "hunter2-password"),
    );
    let debug = format!("{s:?}");
    for leaked in [
        "0123456789abcdefghijklmnop",
        "ghp_verysecretvalue",
        "hunter2-password",
    ] {
        assert!(
            !debug.contains(leaked),
            "{leaked} appears in the debug output"
        );
    }
    assert!(
        debug.contains("GITHUB_TOKEN"),
        "variable names are fine to show"
    );
    assert_eq!(
        s.secret_values(),
        ["sk-0123456789abcdefghijklmnop", "hunter2-password"]
    );
}

#[test]
fn credentials_inside_urls_arguments_and_hooks_do_not_leak_through_formatting() {
    let s = load(
        "\
api_base_url: https://user:ZZLEAKZZurlpw@gateway.example/v1
realtime_url: wss://host.example/realtime?api-key=ZZLEAKZZrtkey
mcp_servers:
  db:
    command: npx
    args: [\"postgresql://u:ZZLEAKZZarg@db/x\"]
hooks:
  pre_command:
    - command: \"curl -H 'Authorization: Bearer ZZLEAKZZhook' https://x\"
",
        MapEnv::new(),
    );
    let debug = format!("{s:?}");
    let listed: String = s
        .entries()
        .into_iter()
        .filter_map(|entry| entry.value)
        .collect::<Vec<_>>()
        .join("\n");
    for shown in [&debug, &listed] {
        assert!(!shown.contains("ZZLEAKZZ"), "{shown}");
    }
    assert_eq!(
        s.entry("api_base_url").unwrap().value.as_deref(),
        Some("https://user:«REDACTED»@gateway.example/v1")
    );
    assert_eq!(
        s.entry("realtime_url").unwrap().value.as_deref(),
        Some("wss://host.example/realtime?api-key=«REDACTED»")
    );
    // The values themselves are untouched: they are what gets called.
    assert_eq!(
        s.api_base_url(),
        "https://user:ZZLEAKZZurlpw@gateway.example/v1"
    );
    assert_eq!(
        s.mcp_servers()["db"].args,
        ["postgresql://u:ZZLEAKZZarg@db/x"]
    );
}

#[test]
fn a_session_change_is_a_new_snapshot_and_keeps_the_ones_before_it() {
    let s = load("approval_mode: yolo\nmodel: file-model\n", MapEnv::new());
    let planned = s.with_approval_mode(ApprovalMode::Plan);
    assert_eq!(
        s.approval_mode(),
        ApprovalMode::Yolo,
        "the original is untouched"
    );
    assert_eq!(planned.approval_mode(), ApprovalMode::Plan);
    assert_eq!(source_of(&planned, "approval_mode"), Source::Session);
    assert_eq!(
        planned.entry("approval_mode").unwrap().value.as_deref(),
        Some("plan")
    );

    // A later `/model` or `/effort` must not put the session back to yolo.
    let next = planned
        .with_model("claude-sonnet-5-5")
        .with_effort(Effort::High)
        .with_provider(ProviderKind::Anthropic);
    assert_eq!(next.approval_mode(), ApprovalMode::Plan);
    assert_eq!(next.model(), "claude-sonnet-5-5");
    assert_eq!(next.effort(), Effort::High);
    assert_eq!(next.provider(), ProviderKind::Anthropic);
    assert_eq!(
        next.entry("provider").unwrap().value.as_deref(),
        Some("anthropic"),
        "the listing and the value cannot disagree"
    );
}

#[test]
fn files_only_3x_read_are_reported() {
    let fixture = Fixture::new("model: m\n");
    fs::write(fixture.dir.path().join("config.toml"), "model = 'x'").unwrap();
    let s = fixture.load(MapEnv::new()).unwrap();
    assert_eq!(s.model(), "m");
    assert_eq!(s.warnings().len(), 1);
    assert_eq!(
        s.warnings()[0].origin,
        Origin::File(fixture.dir.path().join("config.toml"))
    );
}

#[test]
fn enum_names_match_the_registry() {
    fn check<T: Copy + PartialEq + std::fmt::Debug>(
        key: &str,
        all: &[T],
        names: &[&str],
        as_str: fn(T) -> &'static str,
        parse: fn(&str) -> Option<T>,
    ) {
        assert_eq!(lookup(key).unwrap().choices(), names, "{key}");
        assert_eq!(all.len(), names.len(), "{key}");
        for (value, name) in all.iter().zip(names) {
            assert_eq!(as_str(*value), *name);
            assert_eq!(parse(name), Some(*value));
        }
        assert_eq!(parse("nonsense"), None);
    }
    check(
        "provider",
        ProviderKind::ALL,
        ProviderKind::NAMES,
        ProviderKind::as_str,
        ProviderKind::parse,
    );
    check(
        "effort",
        Effort::ALL,
        Effort::NAMES,
        Effort::as_str,
        Effort::parse,
    );
    check(
        "approval_mode",
        ApprovalMode::ALL,
        ApprovalMode::NAMES,
        ApprovalMode::as_str,
        ApprovalMode::parse,
    );
    check(
        "theme",
        ThemeMode::ALL,
        ThemeMode::NAMES,
        ThemeMode::as_str,
        ThemeMode::parse,
    );
    check(
        "tui",
        TuiMode::ALL,
        TuiMode::NAMES,
        TuiMode::as_str,
        TuiMode::parse,
    );
    check(
        "openai_api",
        OpenAiApi::ALL,
        OpenAiApi::NAMES,
        OpenAiApi::as_str,
        OpenAiApi::parse,
    );
    check(
        "shell_autofix",
        ShellAutofix::ALL,
        ShellAutofix::NAMES,
        ShellAutofix::as_str,
        ShellAutofix::parse,
    );

    assert_eq!(
        serde_json::to_string(&ApprovalMode::AutoEdit).unwrap(),
        "\"auto-edit\""
    );
    assert_eq!(
        serde_json::from_str::<ProviderKind>("\"openclaw\"").unwrap(),
        ProviderKind::OpenClaw
    );
}
