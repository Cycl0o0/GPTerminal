use crate::support::{Sandbox, finish};

#[test]
fn version_is_printed_three_ways_in_the_3x_shape() {
    let sandbox = Sandbox::new();
    for args in [&["version"][..], &["--version"], &["-V"]] {
        let run = finish(&mut sandbox.run(args));
        assert_eq!(run.code, Some(0), "{args:?}");
        assert_eq!(
            run.stdout,
            format!("GPTerminal v{}\n", env!("CARGO_PKG_VERSION")),
            "{args:?}"
        );
        assert_eq!(run.stderr, "", "{args:?}");
    }
}

#[test]
fn top_level_help_groups_the_commands_and_ends_with_examples() {
    let sandbox = Sandbox::new();
    let run = finish(&mut sandbox.run(&["--help"]));
    assert_eq!(run.code, Some(0));
    assert_eq!(run.stderr, "");

    let help = run.stdout;
    assert!(help.starts_with("AI assistant for the terminal"), "{help}");
    assert!(help.contains("\nUsage: gpterminal [OPTIONS] [COMMAND]\n"));
    let headings = [
        "\nAsk:\n",
        "\nRun commands:\n",
        "\nCode:\n",
        "\nFiles and media:\n",
        "\nSessions and memory:\n",
        "\nSetup and maintenance:\n",
        "\nOptions:\n",
        "\nExamples:\n",
    ];
    let mut from = 0;
    for heading in headings {
        let at = help[from..]
            .find(heading)
            .unwrap_or_else(|| panic!("{heading:?} is missing or out of order in:\n{help}"));
        from += at;
    }
    assert!(help.contains("  chat          Open a chat, or ask one question\n"));
    assert!(help.contains("(also: fuck)"));
    for option in [
        "--model <MODEL>",
        "--provider <NAME>",
        "--api-key <KEY>",
        "--api-base-url <URL>",
        "--color <WHEN>",
        "-V, --version",
    ] {
        assert!(help.contains(option), "{option} is missing in:\n{help}");
    }
    assert!(!help.contains("__complete"));
    assert!(!help.contains('\u{1b}'), "escape codes in piped help");
    assert!(!help.contains("Your templates"));

    let short = finish(&mut sandbox.run(&["-h"]));
    assert_eq!(short.stdout, help);
    let by_command = finish(&mut sandbox.run(&["help"]));
    assert_eq!(by_command.stdout, help);
}

#[test]
fn command_help_has_usage_options_and_an_example() {
    let sandbox = Sandbox::new();
    let run = finish(&mut sandbox.run(&["agent", "--help"]));
    assert_eq!(run.code, Some(0));
    let help = run.stdout;
    assert!(
        help.contains("Usage: gpterminal agent [OPTIONS] <OBJECTIVE>..."),
        "{help}"
    );
    assert!(help.contains("--approval <MODE>"));
    assert!(help.contains("[possible values: plan, default, auto-edit, yolo]"));
    assert!(help.contains("Global options:"));
    assert!(help.contains("Examples:\n  gpterminal agent "));

    let via_help = finish(&mut sandbox.run(&["help", "config", "set"]));
    assert_eq!(via_help.code, Some(0));
    assert!(via_help.stdout.contains("Usage: gpterminal config set"));
    assert!(via_help.stdout.contains("stays out of the shell history"));
}

#[test]
fn forced_colour_styles_help_on_a_pipe() {
    let sandbox = Sandbox::new();
    let run = finish(&mut sandbox.run(&["--color", "always", "--help"]));
    assert_eq!(run.code, Some(0));
    assert!(
        run.stdout.contains("\u{1b}[1mOptions:\u{1b}[0m"),
        "{}",
        run.stdout
    );
}

#[test]
fn an_unknown_command_is_reported_once_with_the_closest_match() {
    let sandbox = Sandbox::new();
    let run = finish(&mut sandbox.run(&["chta"]));
    assert_eq!(run.code, Some(2));
    assert_eq!(run.stdout, "");
    assert_eq!(
        run.stderr,
        "Error: unknown command \"chta\"\n  hint: did you mean `chat`? `gpterminal --help` lists the commands\n"
    );
}

#[test]
fn a_short_command_with_two_letters_swapped_gets_its_closest_match() {
    let sandbox = Sandbox::new();
    for (typed, meant) in [("fxi", "fix"), ("rnu", "run"), ("fcuk", "fuck")] {
        let run = finish(&mut sandbox.run(&[typed]));
        assert_eq!(run.code, Some(2), "{typed}");
        assert_eq!(
            run.stderr,
            format!(
                "Error: unknown command {typed:?}\n  hint: did you mean `{meant}`? `gpterminal --help` lists the commands\n"
            )
        );
    }
    let far = finish(&mut sandbox.run(&["zzzz"]));
    assert_eq!(
        far.stderr,
        "Error: unknown command \"zzzz\"\n  hint: `gpterminal --help` lists the commands\n"
    );
}

#[test]
fn global_options_may_stand_between_a_command_and_its_subcommand() {
    let sandbox = Sandbox::new();
    let model = finish(&mut sandbox.run(&["config", "--model", "m9", "get", "model"]));
    assert_eq!(model.code, Some(0), "{}", model.stderr);
    assert_eq!(model.stdout, "m9\n");

    let url = finish(&mut sandbox.run(&[
        "config",
        "--api-base-url",
        "http://x.example/v1",
        "get",
        "api_base_url",
    ]));
    assert_eq!(url.stdout, "http://x.example/v1\n");

    let list = finish(&mut sandbox.run(&["config", "--color", "never", "list"]));
    assert_eq!(list.code, Some(0), "{}", list.stderr);
    assert!(list.stdout.starts_with("provider "), "{}", list.stdout);

    // The one option of `config` itself does not go with a subcommand.
    let both = finish(&mut sandbox.run(&["config", "--list-models", "list"]));
    assert_eq!(both.code, Some(2));
    assert_eq!(both.stdout, "");
    assert_eq!(
        both.stderr,
        "Error: --list-models cannot be used with a subcommand of `config`\n  hint: `gpterminal config models` lists the models\n"
    );
}

#[test]
fn a_switch_takes_a_value_after_an_equals_sign_and_the_last_occurrence_wins() {
    let sandbox = Sandbox::new();
    let is_json = |args: &[&str]| {
        let run = finish(&mut sandbox.run(args));
        assert_eq!(run.code, Some(0), "{args:?}: {}", run.stderr);
        run.stdout.starts_with('[')
    };
    assert!(is_json(&["config", "list", "--json"]));
    assert!(is_json(&["config", "list", "--json=true"]));
    assert!(!is_json(&["config", "list", "--json=false"]));
    assert!(is_json(&["config", "list", "--json", "--json"]));
    assert!(!is_json(&["config", "list", "--json", "--json=false"]));
    assert!(is_json(&["config", "list", "--json=false", "--json=1"]));

    let unreadable = finish(&mut sandbox.run(&["config", "list", "--json=maybe"]));
    assert_eq!(unreadable.code, Some(2));
    assert_eq!(
        unreadable.stderr,
        "Error: invalid value \"maybe\" for --json: value was not a boolean\n"
    );

    // Help does not advertise the form.
    let help = finish(&mut sandbox.run(&["config", "list", "--help"]));
    assert!(help.stdout.contains("--json  "), "{}", help.stdout);
    assert!(!help.stdout.contains("BOOL"), "{}", help.stdout);
}

#[test]
fn a_credential_in_an_error_is_masked() {
    const KEY: &str = "sk-proj-SECRETabcdefghijklmnopqrstuvwxyz0123456789";
    let sandbox = Sandbox::new();
    for args in [
        &["config", "set", KEY][..],
        &["config", "get", KEY],
        &["config", "unset", KEY],
        &[KEY],
        &["config", KEY],
        &["init", KEY],
        &["template", "run", KEY],
        &["version", KEY],
    ] {
        let run = finish(&mut sandbox.run(args));
        assert_ne!(run.code, Some(0), "{args:?}");
        assert!(
            run.stderr.starts_with("Error: "),
            "{args:?}: {}",
            run.stderr
        );
        assert!(
            run.stderr.contains("«REDACTED»"),
            "{args:?}: {}",
            run.stderr
        );
        assert!(!run.stderr.contains("SECRET"), "{args:?}: {}", run.stderr);
        assert!(!run.stdout.contains("SECRET"), "{args:?}: {}", run.stdout);
    }
}

#[test]
fn usage_mistakes_exit_with_status_2_and_one_error_block() {
    let sandbox = Sandbox::new();
    let cases: [(&[&str], &str, &str); 11] = [
        (
            &["init", "--zsh"],
            "Error: unknown option `--zsh` for `gpterminal init`",
            "hint: see `gpterminal init --help`",
        ),
        (
            &["abort", "--force", "old"],
            "Error: unknown option `--force` for `gpterminal abort`",
            "hint: see `gpterminal abort --help`",
        ),
        (
            &["explain-diff", "--stagde", "src"],
            "Error: unknown option `--stagde` for `gpterminal explain-diff`",
            "hint: did you mean `--staged`?",
        ),
        (
            &["config", "bogus"],
            "Error: unknown command \"bogus\" for `gpterminal config`",
            "hint: `gpterminal config --help` lists the commands",
        ),
        (
            &["run"],
            "Error: missing <REQUEST>... for `gpterminal run`",
            "hint: usage: gpterminal run <REQUEST>...",
        ),
        (
            &["code", "fix the bug"],
            "Error: unexpected argument \"fix the bug\" for `gpterminal code`",
            "hint: see `gpterminal code --help`",
        ),
        (
            &["agent", "--approval", "yoloo", "x"],
            "Error: invalid value \"yoloo\" for --approval <MODE>",
            "hint: possible values: plan, default, auto-edit, yolo",
        ),
        (
            &["vibe", "-rf", "x"],
            "Error: unknown option `-r` for `gpterminal vibe`",
            "hint: put `--` before text that starts with a dash: `gpterminal vibe -- -r ...`",
        ),
        (
            &["config", "usage", "--daily", "--weekly"],
            "Error: --daily cannot be used with --weekly",
            "hint: see `gpterminal config usage --help`",
        ),
        (
            &["init", "tcsh"],
            "Error: invalid value \"tcsh\" for <SHELL>",
            "hint: possible values: bash, zsh, fish, powershell",
        ),
        (
            &["completion", "tcsh"],
            "Error: invalid value \"tcsh\" for <SHELL>",
            "hint: possible values: bash, zsh, fish, powershell",
        ),
    ];
    for (args, error, hint) in cases {
        let run = finish(&mut sandbox.run(args));
        assert_eq!(run.code, Some(2), "{args:?}: {}", run.stderr);
        assert_eq!(run.stdout, "", "{args:?}");
        assert_eq!(run.stderr, format!("{error}\n  {hint}\n"), "{args:?}");
    }

    let range = finish(&mut sandbox.run(&["agent", "--max-steps", "0", "x"]));
    assert_eq!(range.code, Some(2));
    assert_eq!(
        range.stderr,
        "Error: invalid value \"0\" for --max-steps <N>: it must be a whole number, 1 or greater\n"
    );
    let negative = finish(&mut sandbox.run(&["agent", "fix", "it", "--max-steps", "-1"]));
    assert_eq!(negative.code, Some(2));
    assert_eq!(
        negative.stderr,
        "Error: invalid value \"-1\" for --max-steps <N>: it must be a whole number, 1 or greater\n"
    );
    // Not a mistake: 3.x accepted `--stdio=false` and ignored it, and
    // there is no other transport. With nothing on its input, the server
    // says it is ready and ends.
    let serve = finish(sandbox.run(&["serve", "--stdio=false"]).write_stdin(""));
    assert_eq!(serve.code, Some(0), "{}", serve.stderr);
    assert!(
        serve
            .stdout
            .starts_with(r#"{"type":"ready","schema_version":1"#),
        "{}",
        serve.stdout
    );
}

#[test]
fn a_bad_global_option_value_is_a_usage_error() {
    let sandbox = Sandbox::new();
    let provider = finish(&mut sandbox.run(&["--provider", "claude", "config", "get", "model"]));
    assert_eq!(provider.code, Some(2));
    assert_eq!(
        provider.stderr,
        "Error: invalid value \"claude\" for --provider <NAME>\n  hint: possible values: openai, anthropic, gemini, openclaw\n"
    );

    let url = finish(&mut sandbox.run(&["--api-base-url", "notaurl", "config", "get", "model"]));
    assert_eq!(url.code, Some(2));
    assert_eq!(url.stdout, "");
    assert_eq!(
        url.stderr,
        "Error: --api-base-url: api_base_url must be a URL starting with http:// or https://\n"
    );
}

#[test]
fn without_a_command_and_without_a_credential_the_overview_says_what_is_missing() {
    let sandbox = Sandbox::new();
    let run = finish(&mut sandbox.run(&[]));
    assert_eq!(run.code, Some(0));
    assert_eq!(
        run.stderr,
        "! no API key configured for openai; run `gpterminal setup` or set OPENAI_API_KEY\n\n"
    );
    let overview = run.stdout;
    assert!(overview.starts_with("Ask "), "{overview}");
    assert!(
        overview.contains(
            "Run commands           vibe  run  fix  gptdo  agent  risk  suggest  shell\n"
        ),
        "{overview}"
    );
    assert!(overview.contains("\nTry\n  gpterminal chat "), "{overview}");
    assert!(
        overview.lines().count() < 20,
        "the overview is short:\n{overview}"
    );
    assert!(
        !sandbox.config_dir().exists(),
        "showing the overview writes nothing"
    );
}

#[test]
fn the_overview_judges_readiness_by_provider_and_endpoint() {
    let sandbox = Sandbox::new();
    // An Anthropic key is enough for Anthropic.
    let anthropic = finish(
        sandbox
            .run(&[])
            .env("GPTERMINAL_PROVIDER", "anthropic")
            .env("ANTHROPIC_API_KEY", "sk-ant-test-0123456789abcdef"),
    );
    assert_eq!(anthropic.stderr, "");
    assert!(
        anthropic
            .stdout
            .starts_with("ok anthropic is configured, model claude-sonnet-5-5\n\nAsk "),
        "{}",
        anthropic.stdout
    );
    assert!(!anthropic.stdout.contains("sk-ant-test"));

    // A local OpenAI-compatible server needs no key at all.
    let local = finish(
        sandbox
            .run(&["--model", "llama3"])
            .env("OPENAI_API_BASE_URL", "http://localhost:11434/v1"),
    );
    assert_eq!(local.stderr, "");
    assert!(
        local
            .stdout
            .starts_with("ok openai is configured, model llama3, at http://localhost:11434/v1\n"),
        "{}",
        local.stdout
    );

    let openclaw = finish(sandbox.run(&[]).env("GPTERMINAL_PROVIDER", "openclaw"));
    assert_eq!(
        openclaw.stderr,
        "! no gateway URL configured for openclaw; run `gpterminal setup` or set OPENCLAW_URL\n\n"
    );
}

#[test]
fn a_broken_config_file_stops_model_commands_and_nothing_else() {
    let sandbox = Sandbox::new();
    sandbox.write_config("provider: [anthropic\n");

    // Commands that need no settings do not look at the file.
    for args in [&["version"][..], &["init", "bash"], &["completion", "zsh"]] {
        let run = finish(&mut sandbox.run(args));
        assert_eq!(run.code, Some(0), "{args:?}");
        assert_eq!(run.stderr, "", "{args:?}");
    }

    // A command that talks to a provider refuses, with the line to fix.
    let chat = finish(&mut sandbox.run(&["chat", "hello"]));
    assert_eq!(chat.code, Some(1));
    assert_eq!(chat.stdout, "");
    assert!(chat.stderr.starts_with("Error: "), "{}", chat.stderr);
    assert!(chat.stderr.contains("is not a valid settings file"));
    assert!(chat.stderr.contains("\n  hint: fix line 2 of "));
    assert!(!chat.stderr.contains("not wired"));

    // A command that only reads state runs on defaults and says so.
    let get = finish(&mut sandbox.run(&["config", "get", "provider"]));
    assert_eq!(get.code, Some(0));
    assert_eq!(get.stdout, "openai\n");
    assert!(
        get.stderr.starts_with("! ignoring the config file: "),
        "{}",
        get.stderr
    );

    let overview = finish(&mut sandbox.run(&[]));
    assert_eq!(overview.code, Some(0));
    assert!(overview.stderr.starts_with("! ignoring the config file: "));

    // Nothing is written to a file that does not parse.
    let set = finish(&mut sandbox.run(&["config", "set", "model", "x"]));
    assert_eq!(set.code, Some(1));
    assert!(
        set.stderr
            .contains("nothing is written to it until it parses")
    );
    assert_eq!(sandbox.read_config(), "provider: [anthropic\n");
}

#[test]
fn an_invalid_value_in_the_environment_stops_model_commands_and_names_the_variable() {
    let sandbox = Sandbox::new();
    let chat = finish(
        sandbox
            .run(&["chat", "hello"])
            .env("GPTERMINAL_PROVIDER", "claude"),
    );
    assert_eq!(chat.code, Some(1));
    assert_eq!(chat.stdout, "");
    assert!(
        chat.stderr
            .starts_with("Error: GPTERMINAL_PROVIDER: provider must be one of: openai, anthropic, gemini, openclaw\n"),
        "{}",
        chat.stderr
    );
    assert!(
        chat.stderr
            .contains("\n  hint: unset GPTERMINAL_PROVIDER or give it a valid value"),
        "{}",
        chat.stderr
    );

    // A command that only reads state runs without the variable and says so.
    let get = finish(
        sandbox
            .run(&["config", "get", "provider"])
            .env("GPTERMINAL_PROVIDER", "claude"),
    );
    assert_eq!(get.code, Some(0), "{}", get.stderr);
    assert_eq!(get.stdout, "openai\n");
    assert!(
        get.stderr
            .starts_with("! ignoring GPTERMINAL_PROVIDER: provider must be one of"),
        "{}",
        get.stderr
    );
}
