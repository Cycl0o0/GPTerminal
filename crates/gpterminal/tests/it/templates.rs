use crate::support::{Sandbox, finish};

const EXPLAIN: &str = "name: explain\n\
description: \"Explain a concept simply\"\n\
system_prompt: |\n  Target audience: {{audience}}.\n\
input_mode: args\n\
variables:\n  audience: \"developers\"\n\
stream: true\n";

/// What a template run ends in when no provider has a credential: reaching
/// it proves that the command line was resolved to the template and that
/// the run got as far as asking for the provider.
const REACHED_THE_TEMPLATE: &str = "Error: no API key configured for openai\n  \
     hint: run `gpterminal setup` or set OPENAI_API_KEY\n";

#[test]
fn create_writes_a_starter_that_list_then_shows() {
    let sandbox = Sandbox::new();
    let empty = finish(&mut sandbox.run(&["template", "list"]));
    assert_eq!(empty.code, Some(0));
    assert_eq!(empty.stdout, "");
    assert!(
        empty.stderr.starts_with("- no templates in "),
        "{}",
        empty.stderr
    );

    let create = finish(&mut sandbox.run(&["template", "create", "explain"]));
    assert_eq!(create.code, Some(0), "{}", create.stderr);
    assert!(
        create.stdout.starts_with("ok created template "),
        "{}",
        create.stdout
    );
    assert!(create.stdout.contains("explain.yaml\n"));
    assert!(sandbox.templates_dir().join("explain.yaml").is_file());

    let list = finish(&mut sandbox.run(&["template", "list"]));
    assert_eq!(list.code, Some(0));
    assert_eq!(list.stderr, "");
    let rows: Vec<Vec<&str>> = list
        .stdout
        .lines()
        .map(|line| {
            line.split("  ")
                .map(str::trim)
                .filter(|cell| !cell.is_empty())
                .collect()
        })
        .collect();
    assert_eq!(
        rows,
        [
            vec!["name", "description", "run with"],
            vec!["explain", "A custom template", "gpterminal explain"],
        ]
    );
    // Bare `template` lists too.
    assert_eq!(finish(&mut sandbox.run(&["template"])).stdout, list.stdout);

    let again = finish(&mut sandbox.run(&["template", "create", "explain"]));
    assert_eq!(again.code, Some(1));
    assert!(
        again
            .stderr
            .starts_with("Error: template explain already exists at ")
    );
}

#[test]
fn create_refuses_names_that_are_unsafe_or_taken_by_a_command() {
    let sandbox = Sandbox::new();
    let escape = finish(&mut sandbox.run(&["template", "create", "../outside"]));
    assert_eq!(escape.code, Some(2));
    assert!(
        escape
            .stderr
            .starts_with("Error: \"../outside\" cannot be a template name\n  hint: "),
        "{}",
        escape.stderr
    );
    assert!(!sandbox.config_dir().exists());

    for taken in ["chat", "fuck", "help"] {
        let run = finish(&mut sandbox.run(&["template", "create", taken]));
        assert_eq!(run.code, Some(2), "{taken}");
        assert!(
            run.stderr.starts_with(&format!(
                "Error: {taken} is a built-in command and cannot be a template name\n"
            )),
            "{}",
            run.stderr
        );
    }
}

#[test]
fn a_template_is_a_command_of_its_own() {
    let sandbox = Sandbox::new();
    sandbox.write_template("explain.yaml", EXPLAIN);

    let run = finish(&mut sandbox.run(&[
        "explain",
        "--var-audience",
        "beginners",
        "how",
        "tar",
        "works",
    ]));
    assert_eq!(run.code, Some(1));
    assert_eq!(run.stderr, REACHED_THE_TEMPLATE);

    let by_name = finish(&mut sandbox.run(&["template", "run", "explain", "recursion"]));
    assert_eq!(by_name.stderr, REACHED_THE_TEMPLATE);

    // Global options work before and after the template's name.
    let with_globals =
        finish(&mut sandbox.run(&["--model", "m", "explain", "x", "--provider", "gemini"]));
    assert!(
        with_globals
            .stderr
            .starts_with("Error: no API key configured for gemini\n"),
        "{}",
        with_globals.stderr
    );
}

#[test]
fn template_run_takes_the_same_command_line_as_the_templates_own_command() {
    let sandbox = Sandbox::new();
    sandbox.write_template("explain.yaml", EXPLAIN);
    for args in [
        &["template", "run", "explain", "--", "-v", "means", "what"][..],
        &["template", "run", "explain", "hi", "--model", "m"],
        &[
            "template",
            "run",
            "explain",
            "--var-audience=beginners",
            "hi",
        ],
        &["template", "--color", "never", "run", "explain", "hi"],
        &["explain", "--", "-v", "means", "what"],
    ] {
        let run = finish(&mut sandbox.run(args));
        assert_eq!(run.code, Some(1), "{args:?}");
        assert_eq!(run.stderr, REACHED_THE_TEMPLATE, "{args:?}");
    }

    let dash = finish(&mut sandbox.run(&["template", "run", "explain", "-v", "means", "what"]));
    assert_eq!(dash.code, Some(2));
    assert_eq!(
        dash.stderr,
        "Error: unknown option `-v` for `gpterminal template run explain`\n  \
         hint: put `--` before text that starts with a dash: `gpterminal template run explain -- -v ...`\n"
    );
}

#[test]
fn a_template_run_on_a_broken_config_file_fails_on_it_once() {
    let sandbox = Sandbox::new();
    sandbox.write_template("explain.yaml", EXPLAIN);
    sandbox.write_config("model: [x\n");

    for args in [
        &["template", "run", "explain", "hi"][..],
        &["explain", "hi"],
    ] {
        let run = finish(&mut sandbox.run(args));
        assert_eq!(run.code, Some(1), "{args:?}");
        assert_eq!(
            run.stderr.matches("is not a valid settings file").count(),
            1,
            "{args:?}: {}",
            run.stderr
        );
        assert!(
            run.stderr.starts_with("Error: "),
            "{args:?}: {}",
            run.stderr
        );
        assert!(!run.stderr.contains("ignoring the config file"), "{args:?}");
    }

    // Listing touches no setting: it runs, and says the file is set aside.
    let list = finish(&mut sandbox.run(&["template", "list"]));
    assert_eq!(list.code, Some(0));
    assert!(
        list.stderr.starts_with("! ignoring the config file: "),
        "{}",
        list.stderr
    );
    assert!(list.stdout.contains("explain "), "{}", list.stdout);
}

#[test]
fn a_template_has_help_and_is_listed_in_the_top_level_help() {
    let sandbox = Sandbox::new();
    sandbox.write_template("explain.yaml", EXPLAIN);

    let own = finish(&mut sandbox.run(&["explain", "--help"]));
    assert_eq!(own.code, Some(0));
    assert!(
        own.stdout.starts_with("Explain a concept simply\n"),
        "{}",
        own.stdout
    );
    assert!(
        own.stdout
            .contains("Usage: gpterminal explain [OPTIONS] [INPUT]...")
    );
    assert!(own.stdout.contains("--var-audience <VALUE>"));
    assert!(
        own.stdout
            .contains("Value of {{audience}} [default: developers]")
    );

    let via_help = finish(&mut sandbox.run(&["help", "explain"]));
    assert_eq!(via_help.stdout, own.stdout);

    // Behind `template run` the template has the same help, and `template
    // run` lists the templates it can run.
    let via_run = finish(&mut sandbox.run(&["template", "run", "explain", "--help"]));
    assert_eq!(via_run.code, Some(0));
    assert!(
        via_run
            .stdout
            .contains("Usage: gpterminal template run explain [OPTIONS] [INPUT]..."),
        "{}",
        via_run.stdout
    );
    assert!(via_run.stdout.contains("--var-audience <VALUE>"));
    let run_help = finish(&mut sandbox.run(&["template", "run", "--help"]));
    assert!(
        run_help
            .stdout
            .contains("Usage: gpterminal template run [OPTIONS] <NAME>"),
        "{}",
        run_help.stdout
    );
    assert!(
        run_help
            .stdout
            .contains("\nTemplates:\n  explain  Explain a concept simply\n"),
        "{}",
        run_help.stdout
    );
    // After `--` the word is input, as everywhere.
    let input = finish(&mut sandbox.run(&["template", "run", "explain", "--", "--help"]));
    assert_eq!(input.stderr, REACHED_THE_TEMPLATE);

    let top = finish(&mut sandbox.run(&["--help"]));
    assert!(
        top.stdout
            .contains("\nYour templates:\n  explain       Explain a concept simply\n\nOptions:\n"),
        "{}",
        top.stdout
    );
    let overview = finish(&mut sandbox.run(&[]));
    assert!(
        overview.stdout.contains("Your templates         explain\n"),
        "{}",
        overview.stdout
    );
}

#[test]
fn what_a_template_file_holds_cannot_drive_the_terminal_from_help() {
    let sandbox = Sandbox::new();
    sandbox.write_template(
        "osc.yaml",
        "description: \"Title\\e]0;PWNED\\a\"\nvariables:\n  a: \"x\\e]0;PWNED-TITLE\\a\\e[2J\\e[5mBLINK\\nSECOND LINE\\e]52;c;ZWNobyBwd25lZA==\\a\"\n",
    );
    for args in [
        &["osc", "--help"][..],
        &["template", "run", "osc", "--help"],
        &["--help"],
        &["template", "run", "--help"],
        &["template", "list"],
    ] {
        let plain = finish(&mut sandbox.run(args));
        assert_eq!(plain.code, Some(0), "{args:?}");
        assert!(plain.stdout.contains("PWNED"), "{args:?}: {}", plain.stdout);
        assert!(
            !plain.stdout.contains(['\u{1b}', '\u{7}']),
            "{args:?}: {:?}",
            plain.stdout
        );

        // With colour forced, the only escape sequences are the styles.
        let styled = finish(sandbox.run(args).args(["--color", "always"]));
        for sequence in ["\u{1b}]", "\u{1b}[2J", "\u{1b}[5m", "\u{7}"] {
            assert!(
                !styled.stdout.contains(sequence),
                "{args:?}: {:?}",
                styled.stdout
            );
        }
    }
    // Help wraps at 100 columns; the default is one run of words in it.
    let own = finish(&mut sandbox.run(&["osc", "--help"]));
    let words = own.stdout.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        words.contains(
            "[default: x ]0;PWNED-TITLE [2J [5mBLINK SECOND LINE ]52;c;ZWNobyBwd25lZA==]"
        ),
        "{}",
        own.stdout
    );
}

#[test]
fn template_mistakes_are_usage_errors_that_know_the_templates() {
    let sandbox = Sandbox::new();
    sandbox.write_template("explain.yaml", EXPLAIN);

    let typo = finish(&mut sandbox.run(&["explian", "x"]));
    assert_eq!(typo.code, Some(2));
    assert_eq!(
        typo.stderr,
        "Error: unknown command \"explian\"\n  hint: did you mean `explain`? `gpterminal --help` lists the commands\n"
    );

    let variable = finish(&mut sandbox.run(&["explain", "--var-colour", "red", "x"]));
    assert_eq!(variable.code, Some(2));
    assert!(
        variable
            .stderr
            .starts_with("Error: unknown option `--var-colour` for `gpterminal explain`\n"),
        "{}",
        variable.stderr
    );

    let missing = finish(&mut sandbox.run(&["template", "run", "nope", "x"]));
    assert_eq!(missing.code, Some(2));
    assert_eq!(
        missing.stderr,
        "Error: no template is named nope\n  hint: `gpterminal template list` shows the templates\n"
    );
}

#[test]
fn a_built_in_command_wins_over_a_template_of_the_same_name() {
    let sandbox = Sandbox::new();
    sandbox.write_template("version.yaml", "description: Shadowed by the built-in\n");
    sandbox.write_template("tldr.yaml", "description: Summarise\n");

    let builtin = finish(&mut sandbox.run(&["version"]));
    assert!(
        builtin.stdout.starts_with("GPTerminal v"),
        "{}",
        builtin.stdout
    );

    let list = finish(&mut sandbox.run(&["template", "list"]));
    let shadowed = list
        .stdout
        .lines()
        .find(|line| line.starts_with("version "))
        .expect("the shadowed template is listed");
    assert!(
        shadowed.contains("gpterminal template run version  (a built-in command is named version)"),
        "{shadowed}"
    );
    let help = finish(&mut sandbox.run(&["--help"]));
    assert!(
        help.stdout.contains("\nYour templates:\n  tldr "),
        "{}",
        help.stdout
    );
    assert!(!help.stdout.contains("Shadowed by the built-in"));

    // It stays reachable by name.
    let run = finish(&mut sandbox.run(&["template", "run", "version", "x"]));
    assert_eq!(run.stderr, REACHED_THE_TEMPLATE);
}

#[test]
fn a_broken_template_is_reported_where_templates_matter_and_nowhere_else() {
    let sandbox = Sandbox::new();
    sandbox.write_template("broken.yaml", "name: [unclosed\n");
    sandbox.write_template("fine.yaml", "description: Works\n");

    // Other commands neither read the directory nor mention the file.
    for args in [
        &["version"][..],
        &["init", "zsh"],
        &["config", "get", "model"],
    ] {
        let run = finish(&mut sandbox.run(args));
        assert_eq!(run.stderr, "", "{args:?}");
    }

    let list = finish(&mut sandbox.run(&["template", "list"]));
    assert_eq!(list.code, Some(0));
    assert_eq!(
        list.stderr.matches("! skipping ").count(),
        1,
        "{}",
        list.stderr
    );
    assert!(list.stderr.contains("broken.yaml"));
    assert!(list.stdout.contains("fine "));

    let called = finish(&mut sandbox.run(&["broken", "x"]));
    assert_eq!(called.code, Some(1));
    assert!(
        called
            .stderr
            .starts_with("Error: the template broken cannot be used: "),
        "{}",
        called.stderr
    );
    assert!(
        called.stderr.contains("\n  hint: fix "),
        "{}",
        called.stderr
    );
}
