use clap::{CommandFactory, FromArgMatches};
use gpterminal_core::settings::{ApprovalMode, Effort};

use super::*;
use crate::app::tree_with;
use crate::templates::Templates;

/// Reads `line` the way the program does.
fn parse(line: &[&str]) -> Result<Cli, clap::Error> {
    let tree = reading(Cli::command());
    let args = literal::protect(
        &tree,
        std::iter::once("gpterminal")
            .chain(line.iter().copied())
            .map(Into::into)
            .collect(),
    );
    Cli::from_arg_matches(&tree.try_get_matches_from(args)?)
}

fn configured(line: &[&str]) -> Configured {
    match parse(line) {
        Ok(Cli {
            command: Some(Command::Configured(command)),
            ..
        }) => command,
        other => panic!("{line:?} did not parse to a configured command: {other:?}"),
    }
}

fn standalone(line: &[&str]) -> Standalone {
    match parse(line) {
        Ok(Cli {
            command: Some(Command::Standalone(command)),
            ..
        }) => command,
        other => panic!("{line:?} did not parse to a standalone command: {other:?}"),
    }
}

fn error_kind(line: &[&str]) -> clap::error::ErrorKind {
    match parse(line) {
        Ok(cli) => panic!("{line:?} was accepted: {cli:?}"),
        Err(error) => error.kind(),
    }
}

#[test]
fn the_tree_is_internally_consistent() {
    Cli::command().debug_assert();
    reading(tree_with(&Templates::default())).debug_assert();
}

#[test]
fn every_3x_command_and_alias_still_exists() {
    let tree = Cli::command();
    for name in [
        "abort",
        "agent",
        "chat",
        "code",
        "commit",
        "completion",
        "config",
        "doctor",
        "edit",
        "eval",
        "explain-diff",
        "fix",
        "fuck",
        "gptdo",
        "do",
        "imagine",
        "init",
        "memory",
        "read",
        "resume",
        "review",
        "risk",
        "run",
        "s2t",
        "serve",
        "sessions",
        "setup",
        "shell",
        "stats",
        "suggest",
        "t2s",
        "template",
        "translate",
        "update",
        "version",
        "vibe",
        "__complete",
        "__completeNoDesc",
        "learn",
        "gptlearn",
    ] {
        assert!(tree.find_subcommand(name).is_some(), "{name} is missing");
    }

    let config = tree.find_subcommand("config").expect("config");
    for name in [
        "get",
        "set",
        "unset",
        "list",
        "show",
        "usage",
        "models",
        "set-key",
        "set-base-url",
        "set-provider",
        "set-anthropic-key",
        "set-gemini-key",
        "set-model",
        "set-s2t-model",
        "set-t2s-model",
        "set-t2s-voice",
        "set-image-model",
        "set-realtime-model",
        "set-s2t-url",
        "set-t2s-url",
        "set-image-url",
        "set-realtime-url",
        "set-openclaw-url",
        "set-openclaw-token",
        "set-openclaw-agent",
        "set-openclaw-password",
    ] {
        let sub = config.find_subcommand(name);
        assert!(sub.is_some(), "config {name} is missing");
        assert_eq!(
            sub.is_some_and(clap::Command::is_hide_set),
            name.starts_with("set-"),
            "config {name}: only the set-* commands are hidden"
        );
    }

    let sessions = tree.find_subcommand("sessions").expect("sessions");
    for name in ["list", "show", "rename", "delete", "rm", "remove"] {
        assert!(sessions.find_subcommand(name).is_some(), "sessions {name}");
    }
    let memory = tree.find_subcommand("memory").expect("memory");
    for name in ["list", "set", "delete", "clear", "search"] {
        assert!(memory.find_subcommand(name).is_some(), "memory {name}");
    }
    // `template run` holds the templates and exists in the tree made with
    // them.
    let whole = tree_with(&Templates::default());
    let template = whole.find_subcommand("template").expect("template");
    for name in ["list", "create", "run"] {
        assert!(template.find_subcommand(name).is_some(), "template {name}");
    }
}

#[test]
fn every_visible_command_is_in_exactly_one_help_group() {
    let tree = Cli::command();
    let grouped: Vec<String> = help::groups(&tree)
        .into_iter()
        .flat_map(|group| group.commands)
        .map(|(name, _)| name)
        .collect();
    let mut visible: Vec<String> = tree
        .get_subcommands()
        .filter(|command| !command.is_hide_set())
        .map(|command| command.get_name().to_string())
        .collect();
    let mut sorted = grouped.clone();
    sorted.sort();
    visible.sort();
    assert_eq!(sorted, visible);
    sorted.dedup();
    assert_eq!(sorted.len(), grouped.len(), "a command is listed twice");
}

#[test]
fn every_command_at_every_level_has_a_summary_and_an_example() {
    fn check(command: &clap::Command, path: &str) {
        assert!(command.get_about().is_some(), "{path} has no summary");
        let after = command
            .get_after_help()
            .map(ToString::to_string)
            .unwrap_or_default();
        assert!(
            after.contains("Examples:") && after.contains("gpterminal"),
            "{path} has no example in its help"
        );
        for sub in command.get_subcommands() {
            check(sub, &format!("{path} {}", sub.get_name()));
        }
    }
    // The 3.x entry points of completion scripts are called by scripts and
    // have no help at all.
    let tree = tree_with(&Templates::default());
    for command in tree
        .get_subcommands()
        .filter(|command| !command.get_name().starts_with("__"))
    {
        check(command, command.get_name());
    }
}

#[test]
fn the_program_keeps_its_own_description() {
    // Doc comments on argument structs and subcommand enums must not leak
    // into the descriptions clap shows.
    let tree = Cli::command();
    assert_eq!(
        tree.get_about().map(ToString::to_string).as_deref(),
        Some("AI assistant for the terminal: ask, run and fix commands, write and review code")
    );
    let chat = tree.find_subcommand("chat").expect("chat");
    assert_eq!(
        chat.get_about().map(ToString::to_string).as_deref(),
        Some("Open a chat, or ask one question")
    );
    assert!(
        chat.get_long_about()
            .is_some_and(|about| about.to_string().contains("conversation interface"))
    );
    let config = tree.find_subcommand("config").expect("config");
    assert_eq!(
        config.get_about().map(ToString::to_string).as_deref(),
        Some("Show and change settings")
    );
}

#[test]
fn global_options_are_accepted_before_and_after_the_command() {
    for line in [
        &["--model", "m1", "--provider", "anthropic", "chat", "hi"][..],
        &["chat", "--model", "m1", "--provider", "anthropic", "hi"],
        &["chat", "hi", "--model=m1", "--provider=Anthropic"],
    ] {
        let cli = parse(line).expect("parses");
        assert_eq!(cli.globals.model.as_deref(), Some("m1"), "{line:?}");
        assert!(
            cli.globals
                .provider
                .as_deref()
                .is_some_and(|name| name.eq_ignore_ascii_case("anthropic")),
            "{line:?}"
        );
    }

    let cli = parse(&[
        "--api-key",
        "sk-x",
        "--api-base-url",
        "http://localhost:11434/v1",
        "--color",
        "never",
        "version",
    ])
    .expect("parses");
    let overrides = cli.globals.overrides();
    assert_eq!(
        overrides.api_key.as_ref().map(|key| key.expose()),
        Some("sk-x")
    );
    assert_eq!(
        overrides.api_base_url.as_deref(),
        Some("http://localhost:11434/v1")
    );
    assert_eq!(cli.globals.color, ColorWhen::Never);
}

#[test]
fn global_options_are_accepted_between_a_command_and_its_subcommand() {
    for line in [
        &["config", "--color", "never", "list"][..],
        &["config", "--model", "m9", "get", "model"],
        &["config", "--provider", "anthropic", "models"],
        &[
            "config",
            "--api-base-url",
            "http://x.example/v1",
            "get",
            "api_base_url",
        ],
        &["sessions", "--color", "never", "list"],
        &["memory", "--model", "m9", "list"],
        &["template", "--color=never", "list"],
    ] {
        let cli = parse(line).unwrap_or_else(|error| panic!("{line:?}: {error}"));
        let Some(Command::Configured(command)) = cli.command else {
            panic!("{line:?}");
        };
        let subcommand_was_read = match command {
            Configured::Config(args) => args.command.is_some(),
            Configured::Sessions(args) => args.command.is_some(),
            Configured::Memory(args) => args.command.is_some(),
            Configured::Template(args) => args.command.is_some(),
            other => panic!("{other:?}"),
        };
        assert!(subcommand_was_read, "{line:?}");
    }
    let cli = parse(&["config", "--model", "m9", "get", "model"]).expect("parses");
    assert_eq!(cli.globals.model.as_deref(), Some("m9"));
}

/// The value of the switch `id` on the innermost command of `line`.
fn switch(line: &[&str], id: &str) -> bool {
    let matches = reading(Cli::command())
        .try_get_matches_from(std::iter::once("gpterminal").chain(line.iter().copied()))
        .unwrap_or_else(|error| panic!("{line:?}: {error}"));
    let mut innermost = &matches;
    while let Some((_, deeper)) = innermost.subcommand() {
        innermost = deeper;
    }
    innermost.get_flag(id)
}

#[test]
fn a_switch_takes_its_value_after_an_equals_sign_as_in_3x() {
    let cases: [(&[&str], &str, bool); 22] = [
        (&["vibe", "--yes=false", "list", "files"], "yes", false),
        (&["vibe", "--yes=true", "list", "files"], "yes", true),
        (&["vibe", "-y=false", "x"], "yes", false),
        (&["vibe", "-y=true", "x"], "yes", true),
        (&["abort", "--yes=true", "s"], "yes", true),
        (&["abort", "old", "--yes=false"], "yes", false),
        (&["run", "--yes=true", "list", "files"], "yes", true),
        (&["gptdo", "--json=true", "list", "files"], "json", true),
        (&["gptdo", "--yes=false", "list", "files"], "yes", false),
        (&["agent", "--plan=false", "x"], "plan", false),
        (&["explain-diff", "--staged=true"], "staged", true),
        (&["review", "--staged=false"], "staged", false),
        (&["doctor", "--json=true"], "json", true),
        (&["eval", "--json=false"], "json", false),
        (&["commit", "--apply=false"], "apply", false),
        (&["commit", "--conventional=true"], "conventional", true),
        (&["stats", "--tui=false"], "tui", false),
        (&["update", "--check=true"], "check", true),
        (&["resume", "--export=true", "s"], "export", true),
        (&["code", "--no-tui=true"], "inline", true),
        (&["sessions", "delete", "s", "--force=true"], "yes", true),
        (&["config", "usage", "--daily=true"], "daily", true),
    ];
    for (line, id, expected) in cases {
        assert_eq!(switch(line, id), expected, "{line:?}");
    }
    // The spellings 3.x's parser took for a boolean.
    for (value, expected) in [
        ("1", true),
        ("t", true),
        ("TRUE", true),
        ("0", false),
        ("F", false),
    ] {
        let word = format!("--yes={value}");
        assert_eq!(switch(&["vibe", &word, "x"], "yes"), expected, "{word}");
    }
    assert_eq!(
        error_kind(&["vibe", "--yes=maybe", "x"]),
        clap::error::ErrorKind::ValueValidation
    );
}

#[test]
fn a_switch_does_not_take_the_next_word_for_its_value() {
    match configured(&["gptdo", "--json", "true", "story"]) {
        Configured::Gptdo(args) => {
            assert!(args.json);
            assert_eq!(args.request(), "true story");
        }
        other => panic!("{other:?}"),
    }
    match configured(&["config", "--list-models=false", "list"]) {
        Configured::Config(args) => {
            assert!(!args.list_models);
            assert!(args.command.is_some());
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn an_option_given_twice_takes_its_last_value() {
    assert!(switch(&["vibe", "--yes", "--yes", "x"], "yes"));
    assert!(!switch(&["vibe", "--yes", "x", "--yes=false"], "yes"));
    assert!(switch(&["vibe", "--yes=false", "-y", "x"], "yes"));
    match configured(&["chat", "--session", "a", "hi", "--session", "b"]) {
        Configured::Chat(args) => assert_eq!(args.session.as_deref(), Some("b")),
        other => panic!("{other:?}"),
    }
    match configured(&["agent", "--max-steps", "3", "--max-steps", "7", "x"]) {
        Configured::Agent(args) => assert_eq!(args.max_steps, 7),
        other => panic!("{other:?}"),
    }
    let cli = parse(&["--model", "a", "--model", "b", "chat", "hi"]).expect("parses");
    assert_eq!(cli.globals.model.as_deref(), Some("b"));
    let cli = parse(&["chat", "--color", "always", "hi", "--color=never"]).expect("parses");
    assert_eq!(cli.globals.color, ColorWhen::Never);
}

#[test]
fn help_does_not_mention_the_value_a_switch_may_carry() {
    let mut vibe = Cli::command()
        .find_subcommand("vibe")
        .expect("vibe")
        .clone();
    let help = vibe.render_help().to_string();
    assert!(help.contains("-y, --yes "), "{help}");
    assert!(!help.contains("BOOL"), "{help}");
}

#[test]
fn bad_global_values_are_usage_errors() {
    use clap::error::ErrorKind;
    assert_eq!(
        error_kind(&["--provider", "claude", "chat"]),
        ErrorKind::InvalidValue
    );
    assert_eq!(
        error_kind(&["--color", "sometimes", "chat"]),
        ErrorKind::InvalidValue
    );
}

#[test]
fn free_text_is_joined_with_single_spaces_and_options_may_follow_it() {
    match configured(&["agent", "fix", "the", "tests", "--session", "s", "--plan"]) {
        Configured::Agent(args) => {
            assert_eq!(args.objective(), "fix the tests");
            assert_eq!(args.session.as_deref(), Some("s"));
            assert!(args.plan);
            assert_eq!(args.max_steps, 50);
        }
        other => panic!("{other:?}"),
    }
    match configured(&["gptdo", "-y", "list", "files", "--json"]) {
        Configured::Gptdo(args) => {
            assert_eq!(args.request(), "list files");
            assert!(args.yes && args.json);
        }
        other => panic!("{other:?}"),
    }
    match configured(&["do", "clean", "up"]) {
        Configured::Gptdo(args) => assert_eq!(args.request(), "clean up"),
        other => panic!("{other:?}"),
    }
    match configured(&["translate", "main.py", "modern", "c++", "-o", "main.cpp"]) {
        Configured::Translate(args) => {
            assert_eq!(args.target_language(), "modern c++");
            assert_eq!(
                args.output.as_deref(),
                Some(std::path::Path::new("main.cpp"))
            );
        }
        other => panic!("{other:?}"),
    }
    match configured(&["memory", "set", "editor", "I", "use", "neovim"]) {
        Configured::Memory(memory::MemoryArgs {
            command: Some(memory::MemoryCommand::Set(args)),
        }) => {
            assert_eq!(args.key, "editor");
            assert_eq!(args.value(), "I use neovim");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn text_that_starts_with_a_dash_needs_a_separator() {
    use clap::error::ErrorKind;
    assert_eq!(
        error_kind(&["vibe", "-rf", "something"]),
        ErrorKind::UnknownArgument
    );
    match configured(&["vibe", "--", "-rf", "something"]) {
        Configured::Vibe(args) => assert_eq!(args.description(), "-rf something"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn risk_takes_the_command_literally_from_its_first_word() {
    match configured(&["risk", "rm", "-rf", "/", "--json"]) {
        Configured::Risk(args) => {
            assert_eq!(args.command(), "rm -rf / --json");
            assert!(!args.json);
        }
        other => panic!("{other:?}"),
    }
    match configured(&["risk", "--json", "rm", "-rf", "/"]) {
        Configured::Risk(args) => {
            assert_eq!(args.command(), "rm -rf /");
            assert!(args.json);
        }
        other => panic!("{other:?}"),
    }
    // The form that worked in 3.x.
    match configured(&["risk", "--", "rm", "-rf", "/"]) {
        Configured::Risk(args) => assert_eq!(args.command(), "rm -rf /"),
        other => panic!("{other:?}"),
    }
    match configured(&["risk"]) {
        Configured::Risk(args) => assert_eq!(args.command(), ""),
        other => panic!("{other:?}"),
    }
}

#[test]
fn suggest_never_reads_its_buffer_as_options() {
    for buffer in [
        "--help",
        "-h",
        "--model",
        "--version",
        "git comit -m x",
        "-V",
    ] {
        match configured(&["suggest", buffer]) {
            Configured::Suggest(args) => assert_eq!(args.buffer(), buffer),
            other => panic!("{other:?}"),
        }
    }
    match configured(&["--model", "m1", "suggest", "ls", "--color"]) {
        Configured::Suggest(args) => assert_eq!(args.buffer(), "ls --color"),
        other => panic!("{other:?}"),
    }
    match configured(&["suggest"]) {
        Configured::Suggest(args) => assert_eq!(args.buffer(), ""),
        other => panic!("{other:?}"),
    }
}

#[test]
fn the_completion_shim_takes_its_words_literally() {
    match standalone(&["__complete", "config", "--model", ""]) {
        Standalone::Complete(args) => assert_eq!(args.words, ["config", "--model", ""]),
        other => panic!("{other:?}"),
    }
    match standalone(&["__completeNoDesc", "--help"]) {
        Standalone::CompleteNoDesc(args) => assert_eq!(args.words, ["--help"]),
        other => panic!("{other:?}"),
    }
}

#[test]
fn enumerated_and_ranged_values_are_checked_when_parsing() {
    use clap::error::ErrorKind;
    match configured(&[
        "code",
        "--approval",
        "auto-edit",
        "--effort",
        "HIGH",
        "--no-tui",
    ]) {
        Configured::Code(args) => {
            assert_eq!(args.approval, Some(ApprovalMode::AutoEdit));
            assert_eq!(args.effort, Some(Effort::High));
            assert!(args.inline);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        error_kind(&["agent", "--approval", "yoloo", "x"]),
        ErrorKind::InvalidValue
    );
    assert_eq!(
        error_kind(&["code", "--effort", "hgih"]),
        ErrorKind::InvalidValue
    );
    assert_eq!(
        error_kind(&["agent", "--max-steps", "0", "x"]),
        ErrorKind::ValueValidation
    );
    // A negative number is the option's value, and refused as one.
    for line in [
        &["agent", "fix", "it", "--max-steps", "-1"][..],
        &["imagine", "--n", "-2", "a", "cat"],
        &["learn", "--steps", "-3", "tar"],
        &["t2s", "--speed", "-1.5", "hello"],
    ] {
        assert_eq!(error_kind(line), ErrorKind::ValueValidation, "{line:?}");
    }
    assert_eq!(
        error_kind(&["imagine", "--n", "0", "a", "cat"]),
        ErrorKind::ValueValidation
    );
    assert_eq!(
        error_kind(&["learn", "--steps", "2", "tar"]),
        ErrorKind::ValueValidation
    );
    assert_eq!(
        error_kind(&["s2t", "a.wav", "--format", "docx"]),
        ErrorKind::InvalidValue
    );
    assert_eq!(
        error_kind(&["t2s", "--speed", "0", "hello"]),
        ErrorKind::ValueValidation
    );
    assert_eq!(error_kind(&["init", "tcsh"]), ErrorKind::InvalidValue);
    assert_eq!(error_kind(&["completion", "tcsh"]), ErrorKind::InvalidValue);
}

#[test]
fn unknown_subcommands_and_stray_arguments_are_errors() {
    use clap::error::ErrorKind;
    assert_eq!(error_kind(&["chta"]), ErrorKind::InvalidSubcommand);
    assert_eq!(
        error_kind(&["config", "bogus"]),
        ErrorKind::InvalidSubcommand
    );
    assert_eq!(
        error_kind(&["sessions", "bogus"]),
        ErrorKind::InvalidSubcommand
    );
    assert_eq!(
        error_kind(&["memory", "bogus"]),
        ErrorKind::InvalidSubcommand
    );
    assert_eq!(
        error_kind(&["code", "fix the bug"]),
        ErrorKind::UnknownArgument
    );
    assert_eq!(
        error_kind(&["version", "extra"]),
        ErrorKind::UnknownArgument
    );
    assert_eq!(
        error_kind(&["config", "show", "extra"]),
        ErrorKind::UnknownArgument
    );
    assert_eq!(error_kind(&["sess"]), ErrorKind::InvalidSubcommand);
}

#[test]
fn model_names_the_commands_own_model_where_it_has_one() {
    match configured(&["imagine", "--model", "gpt-image-1", "a", "cat"]) {
        Configured::Imagine(args) => {
            assert_eq!(args.model.as_deref(), Some("gpt-image-1"));
            assert_eq!(args.prompt(), "a cat");
            assert_eq!(args.size, None);
            assert_eq!(args.n, 1);
        }
        other => panic!("{other:?}"),
    }
    match configured(&["s2t", "talk.wav", "--model", "gpt-transcribe"]) {
        Configured::S2t(args) => assert_eq!(args.model.as_deref(), Some("gpt-transcribe")),
        other => panic!("{other:?}"),
    }
    match configured(&[
        "t2s", "--model", "tts-x", "--voice", "cedar", "hello", "there",
    ]) {
        Configured::T2s(args) => {
            assert_eq!(args.model.as_deref(), Some("tts-x"));
            assert_eq!(args.voice.as_deref(), Some("cedar"));
            assert_eq!(args.text(), "hello there");
            assert_eq!(args.format, t2s::AudioFormat::Mp3);
            assert!((args.speed - 1.0).abs() < f64::EPSILON);
        }
        other => panic!("{other:?}"),
    }
    // `code --model` is the global option under its 3.x spelling.
    let cli = parse(&["code", "--model", "gpt-x", "--session", "work"]).expect("parses");
    assert_eq!(cli.globals.model.as_deref(), Some("gpt-x"));
}

#[test]
fn s2t_wants_a_file_or_the_microphone_but_not_both() {
    use clap::error::ErrorKind;
    assert_eq!(error_kind(&["s2t"]), ErrorKind::MissingRequiredArgument);
    assert_eq!(
        error_kind(&["s2t", "a.wav", "--mic"]),
        ErrorKind::ArgumentConflict
    );
    assert_eq!(
        error_kind(&["s2t", "--mic", "--translate"]),
        ErrorKind::ArgumentConflict
    );
    match configured(&["s2t", "--mic", "--recorder", "sox", "--format", "TEXT"]) {
        Configured::S2t(args) => {
            assert!(args.mic);
            assert_eq!(args.recorder, s2t::Recorder::Sox);
            assert_eq!(args.format, s2t::TranscriptFormat::Text);
            assert_eq!(args.audio_file, None);
        }
        other => panic!("{other:?}"),
    }
    match configured(&["s2t", "a.wav", "--format", "verbose_json"]) {
        Configured::S2t(args) => assert_eq!(args.format.as_str(), "verbose_json"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn recorder_names_are_taken_in_any_case_as_3x_took_them() {
    for (typed, recorder) in [
        ("SOX", s2t::Recorder::Sox),
        ("Pw-Record", s2t::Recorder::PwRecord),
        ("Auto", s2t::Recorder::Auto),
    ] {
        match configured(&["s2t", "--mic", "--recorder", typed]) {
            Configured::S2t(args) => assert_eq!(args.recorder, recorder),
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn combinations_3_3_accepted_are_still_accepted() {
    // The microphone options without --mic were ignored, not refused.
    match configured(&["s2t", "a.wav", "--recorder", "ffmpeg", "--device", "hw:1"]) {
        Configured::S2t(args) => {
            assert!(!args.mic);
            assert_eq!(args.recorder, s2t::Recorder::Ffmpeg);
            assert_eq!(args.device.as_deref(), Some("hw:1"));
        }
        other => panic!("{other:?}"),
    }
    match configured(&["sessions", "show", "work", "--json", "--markdown"]) {
        Configured::Sessions(sessions::SessionsArgs {
            command: Some(sessions::SessionsCommand::Show(args)),
            ..
        }) => assert!(args.json && args.markdown),
        other => panic!("{other:?}"),
    }
}

#[test]
fn serve_takes_stdio_in_every_spelling_3x_took() {
    for line in [
        &["serve"][..],
        &["serve", "--stdio"],
        &["serve", "--stdio=true"],
        // Accepted and ignored, as 3.x did: there is no other transport.
        &["serve", "--stdio=false"],
        &["serve", "--stdio=0"],
    ] {
        assert!(matches!(configured(line), Configured::Serve(_)), "{line:?}");
    }
    let help = Cli::command()
        .find_subcommand_mut("serve")
        .expect("serve")
        .render_long_help()
        .to_string();
    // The help names every request and event of the protocol, and does not
    // offer `false` as if it chose something.
    for name in [
        "prompt",
        "approval_response",
        "cancel",
        "config_get",
        "config_set",
        "config_list",
        "sessions_list",
        "session_resume",
        "session_close",
        "models_list",
        "ping",
        "shutdown",
        "ready",
        "session_started",
        "content",
        "thinking",
        "tool_call",
        "tool_result",
        "log",
        "approval_request",
        "usage",
        "done",
        "error",
        "result",
        "pong",
    ] {
        assert!(help.contains(name), "{name} is missing from {help}");
    }
    assert!(!help.contains("possible values"), "{help}");
}

#[test]
fn config_set_takes_an_optional_value_that_may_start_with_a_dash() {
    use config::{ConfigArgs, ConfigCommand};
    match configured(&["config", "set", "max_tokens", "-5"]) {
        Configured::Config(ConfigArgs {
            command: Some(ConfigCommand::Set(args)),
            ..
        }) => {
            assert_eq!(args.key, "max_tokens");
            assert_eq!(args.value.as_deref(), Some("-5"));
        }
        other => panic!("{other:?}"),
    }
    match configured(&["config", "set", "api_key"]) {
        Configured::Config(ConfigArgs {
            command: Some(ConfigCommand::Set(args)),
            ..
        }) => assert_eq!(args.value, None),
        other => panic!("{other:?}"),
    }
    match configured(&["config", "set-openclaw-password"]) {
        Configured::Config(ConfigArgs {
            command: Some(ConfigCommand::Legacy(legacy)),
            ..
        }) => assert_eq!(legacy.target(), ("openclaw_password", None)),
        other => panic!("{other:?}"),
    }
    match configured(&["config", "set-base-url", "http://localhost:11434/v1"]) {
        Configured::Config(ConfigArgs {
            command: Some(ConfigCommand::Legacy(legacy)),
            ..
        }) => assert_eq!(
            legacy.target(),
            ("api_base_url", Some("http://localhost:11434/v1"))
        ),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        error_kind(&["config", "usage", "--daily", "--weekly"]),
        clap::error::ErrorKind::ArgumentConflict
    );
}

#[test]
fn every_legacy_set_command_writes_a_setting_that_exists() {
    let tree = Cli::command();
    let config = tree.find_subcommand("config").expect("config");
    let mut seen = std::collections::BTreeSet::new();
    for sub in config.get_subcommands().filter(|sub| sub.is_hide_set()) {
        let line = ["config", sub.get_name(), "value"];
        match configured(&line) {
            Configured::Config(config::ConfigArgs {
                command: Some(config::ConfigCommand::Legacy(legacy)),
                ..
            }) => {
                let (key, value) = legacy.target();
                assert_eq!(value, Some("value"));
                assert!(
                    gpterminal_core::settings::lookup(key).is_some(),
                    "{} writes the unknown setting {key}",
                    sub.get_name()
                );
                assert!(seen.insert(key), "{key} is written by two commands");
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(seen.len(), 19);
}

#[test]
fn the_shell_command_line_follows_bash() {
    use shell::ShellAction;
    use std::ffi::OsString;

    let words = |args: &[&str]| -> Vec<OsString> { args.iter().map(Into::into).collect() };
    match standalone(&["shell"]) {
        Standalone::Shell(args) => {
            assert_eq!(args.action, None);
            assert_eq!(args.command, None);
            assert!(args.args.is_empty());
        }
        other => panic!("{other:?}"),
    }
    match standalone(&["shell", "-c", "echo \"$0 $1\"", "name", "--flag"]) {
        Standalone::Shell(args) => {
            assert_eq!(args.command.as_deref(), Some("echo \"$0 $1\""));
            assert_eq!(args.args, words(&["name", "--flag"]));
        }
        other => panic!("{other:?}"),
    }
    match standalone(&[
        "shell",
        "--login",
        "--norc",
        "--noprofile",
        "deploy.sh",
        "-x",
        "prod",
    ]) {
        Standalone::Shell(args) => {
            assert!(args.login && args.norc && args.noprofile);
            assert_eq!(args.args, words(&["deploy.sh", "-x", "prod"]));
        }
        other => panic!("{other:?}"),
    }
    for (word, action) in [
        ("install", ShellAction::Install),
        ("uninstall", ShellAction::Uninstall),
        ("status", ShellAction::Status),
    ] {
        match standalone(&["shell", word]) {
            Standalone::Shell(args) => assert_eq!(args.action, Some(action)),
            other => panic!("{other:?}"),
        }
    }
    // After `-c` or a script, the same words are plain arguments.
    match standalone(&["shell", "-c", "echo $0", "install"]) {
        Standalone::Shell(args) => {
            assert_eq!(args.action, None);
            assert_eq!(args.args, words(&["install"]));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn learn_takes_a_topic_or_resumes_or_lists() {
    use clap::error::ErrorKind;
    match configured(&[
        "learn", "undo", "my", "last", "commit", "--level", "advanced",
    ]) {
        Configured::Learn(args) => {
            assert_eq!(args.topic(), "undo my last commit");
            assert_eq!(args.level, learn::Level::Advanced);
            assert_eq!(args.steps, None);
            assert_eq!(args.resume, None);
        }
        other => panic!("{other:?}"),
    }
    match configured(&["gptlearn", "tar", "--steps", "5", "--keep", "--no-practice"]) {
        Configured::Learn(args) => {
            assert_eq!(args.steps, Some(5));
            assert!(args.keep && args.no_practice);
            assert_eq!(args.level.as_str(), "beginner");
        }
        other => panic!("{other:?}"),
    }
    match configured(&["learn", "--resume"]) {
        Configured::Learn(args) => assert_eq!(args.resume, Some(None)),
        other => panic!("{other:?}"),
    }
    match configured(&["learn", "--resume", "tar-basics"]) {
        Configured::Learn(args) => assert_eq!(args.resume, Some(Some("tar-basics".into()))),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        error_kind(&["learn", "--list", "tar"]),
        ErrorKind::ArgumentConflict
    );
}

#[test]
fn options_added_in_4_0_parse_where_the_decisions_put_them() {
    match configured(&["chat", "--approval", "plan", "--yes", "--inline", "hello"]) {
        Configured::Chat(args) => {
            assert_eq!(args.approval, Some(ApprovalMode::Plan));
            assert!(args.yes && args.inline);
            assert_eq!(args.prompt(), "hello");
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        configured(&["fix", "--yes", "--rerun"]),
        Configured::Fix(fix::FixArgs {
            yes: true,
            rerun: true,
            ..
        })
    ));
    assert!(matches!(
        configured(&["fuck"]),
        Configured::Fix(fix::FixArgs {
            yes: false,
            rerun: false,
            ..
        })
    ));
    // What the 3.x PowerShell integration passes on is taken and ignored,
    // flags among it included, and help does not mention it.
    match configured(&["fix", "--yes", "git", "psuh", "-f", "--rerun"]) {
        Configured::Fix(args) => {
            assert!(args.yes && !args.rerun);
            assert_eq!(args.ignored, ["git", "psuh", "-f", "--rerun"]);
        }
        other => panic!("{other:?}"),
    }
    let help = Cli::command()
        .find_subcommand_mut("fix")
        .expect("fix")
        .render_long_help()
        .to_string();
    assert!(
        !help.contains("IGNORED") && !help.contains("$args"),
        "{help}"
    );
    assert!(matches!(
        configured(&["commit", "--apply", "-y"]),
        Configured::Commit(commit::CommitArgs {
            apply: true,
            yes: true,
            conventional: false
        })
    ));
    assert!(matches!(
        configured(&["doctor", "--online", "--json"]),
        Configured::Doctor(doctor::DoctorArgs {
            json: true,
            online: true
        })
    ));
    assert!(matches!(
        configured(&["update", "--check", "--json"]),
        Configured::Update(update::UpdateArgs {
            check: true,
            json: true
        })
    ));
    assert!(matches!(
        configured(&["stats", "--json"]),
        Configured::Stats(stats::StatsArgs {
            tui: false,
            json: true
        })
    ));
    assert!(matches!(
        configured(&["sessions", "--json"]),
        Configured::Sessions(sessions::SessionsArgs {
            json: true,
            command: None
        })
    ));
    match configured(&["sessions", "rm", "old", "--force"]) {
        Configured::Sessions(sessions::SessionsArgs {
            command: Some(sessions::SessionsCommand::Delete(args)),
            ..
        }) => assert!(args.yes && args.session == "old"),
        other => panic!("{other:?}"),
    }
    match configured(&["resume"]) {
        Configured::Resume(args) => assert_eq!(args.session, None),
        other => panic!("{other:?}"),
    }
    match configured(&["read", "notes.txt", "what", "is", "this"]) {
        Configured::Read(args) => {
            assert_eq!(args.source.as_deref(), Some("notes.txt"));
            assert_eq!(args.question(), "what is this");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn the_color_option_is_found_before_clap_runs() {
    let args = |line: &[&str]| -> Vec<std::ffi::OsString> { line.iter().map(Into::into).collect() };
    let found = |line: &[&str]| {
        literal::color_option(&args(line)).map(|value| value.to_string_lossy().into_owned())
    };
    assert_eq!(
        found(&["gpterminal", "--color", "never", "bogus"]),
        Some("never".into())
    );
    assert_eq!(
        found(&["gpterminal", "bogus", "--color=always"]),
        Some("always".into())
    );
    assert_eq!(
        found(&["gpterminal", "chat", "--", "--color", "never"]),
        None
    );
    assert_eq!(found(&["gpterminal", "chat"]), None);
}

#[test]
fn a_template_command_line_has_its_variables_as_options() {
    use crate::templates::{InputMode, Template};
    use std::collections::BTreeMap;

    let template = Template {
        name: "explain".into(),
        description: "Explain a concept simply".into(),
        system_prompt: "Audience: {{audience}}".into(),
        input_mode: InputMode::Args,
        variables: BTreeMap::from([
            ("audience".to_string(), "developers".to_string()),
            ("tone".to_string(), "dry".to_string()),
            ("not an option".to_string(), "x".to_string()),
        ]),
        stream: true,
        use_tools: false,
        path: "explain.yaml".into(),
    };
    let command = template::invocation(&template, "gpterminal");
    let matches = command
        .try_get_matches_from([
            "explain",
            "--var-audience",
            "beginners",
            "how",
            "tar",
            "works",
        ])
        .expect("parses");
    let run = template::TemplateRun::from_matches(template.clone(), &matches);
    assert_eq!(run.input(), "how tar works");
    assert_eq!(
        run.variables,
        BTreeMap::from([("audience".to_string(), "beginners".to_string())])
    );
    assert_eq!(run.template, template);

    let unknown = template::invocation(&template, "gpterminal")
        .try_get_matches_from(["explain", "--var-colour", "red", "x"])
        .expect_err("an undeclared variable is an error");
    assert_eq!(unknown.kind(), clap::error::ErrorKind::UnknownArgument);
}

#[test]
fn what_a_template_file_holds_reaches_help_on_one_line_without_control_characters() {
    use crate::templates::{InputMode, Template};
    use std::collections::BTreeMap;

    let default = "x\u{1b}]0;TITLE\u{7}\u{1b}[2J\u{1b}[5mBLINK\nSECOND LINE\u{9b}31m";
    let template = Template {
        name: "osc".into(),
        description: "Plain".into(),
        system_prompt: String::new(),
        input_mode: InputMode::Args,
        variables: BTreeMap::from([("a".to_string(), default.to_string())]),
        stream: false,
        use_tools: false,
        path: "osc.yaml".into(),
    };
    let mut command = template::invocation(&template, "gpterminal").styles(help::STYLES);
    let unstyled = command.render_long_help().to_string();
    for line in unstyled.lines() {
        assert!(!line.contains(char::is_control), "{line:?}");
    }
    let words = unstyled.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        words.contains("Value of {{a}} [default: x ]0;TITLE [2J [5mBLINK SECOND LINE 31m]"),
        "{unstyled}"
    );
    // Styled, help holds escape sequences of its own, and none from the file.
    let styled = command.render_long_help().ansi().to_string();
    for sequence in ["\u{1b}]0;", "\u{1b}[2J", "\u{1b}[5m", "\u{7}", "\u{9b}"] {
        assert!(!styled.contains(sequence), "{styled:?}");
    }
    // The variable itself is not touched: it is what the model is given.
    let run = template::TemplateRun::from_matches(
        template.clone(),
        &template::invocation(&template, "gpterminal")
            .try_get_matches_from(["osc"])
            .expect("parses"),
    );
    assert_eq!(run.template.variables["a"], default);
}

#[test]
fn a_model_option_anywhere_on_the_line_names_the_commands_own_model() {
    for line in [
        &["--model", "gpt-image-1", "imagine", "a", "cat"][..],
        &["imagine", "--model", "gpt-image-1", "a", "cat"],
        &["imagine", "a", "cat", "--model", "gpt-image-1"],
    ] {
        match configured(line) {
            Configured::Imagine(args) => {
                assert_eq!(args.model.as_deref(), Some("gpt-image-1"), "{line:?}");
            }
            other => panic!("{other:?}"),
        }
    }
    let tree = Cli::command();
    for command in tree.get_subcommands() {
        let line = match command.get_name() {
            "imagine" | "t2s" => vec![command.get_name(), "x"],
            "s2t" => vec!["s2t", "a.wav"],
            _ => continue,
        };
        assert!(configured(&line).has_its_own_model(), "{line:?}");
    }
    assert!(!configured(&["code"]).has_its_own_model());
    assert!(!configured(&["chat", "hi"]).has_its_own_model());
}
