use super::*;

fn command(line: &str) -> Command {
    match parse(line) {
        Some(Ok(command)) => command,
        other => panic!("{line:?} gave {other:?}"),
    }
}

fn error(line: &str) -> SlashError {
    match parse(line) {
        Some(Err(error)) => error,
        other => panic!("{line:?} gave {other:?}"),
    }
}

#[test]
fn the_catalog_is_the_command_list_of_the_design_in_its_order() {
    let usages: Vec<String> = CATALOG.iter().map(Entry::usage).collect();
    assert_eq!(
        usages,
        [
            "/help",
            "/clear",
            "/compact",
            "/model [id]",
            "/effort [level]",
            "/approval [mode]",
            "/tokens",
            "/diff",
            "/status",
            "/undo",
            "/add <path>",
            "/save [name]",
            "/copy",
            "/mcp",
            "/quit",
        ]
    );
    for entry in &CATALOG {
        assert!(!entry.summary.is_empty() && !entry.summary.ends_with('.'));
        assert!(!entry.summary.contains('\n'), "{}", entry.name);
    }
}

#[test]
fn no_two_commands_answer_to_the_same_name() {
    let mut names: Vec<&str> = CATALOG
        .iter()
        .flat_map(|entry| std::iter::once(entry.name).chain(entry.aliases.iter().copied()))
        .collect();
    let listed = names.len();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), listed);
    for name in names {
        assert!(
            name.chars().all(|c| c.is_ascii_lowercase()),
            "{name} could not be typed in any case"
        );
    }
}

#[test]
fn every_entry_reads_as_its_own_command_under_each_of_its_names() {
    let expected = [
        Command::Help,
        Command::Clear,
        Command::Compact,
        Command::Model(None),
        Command::Effort(None),
        Command::Approval(None),
        Command::Tokens,
        Command::Diff,
        Command::Status,
        Command::Undo,
        Command::Add("notes.txt".to_owned()),
        Command::Save(None),
        Command::Copy,
        Command::Mcp,
        Command::Quit,
    ];
    for (entry, expected) in CATALOG.iter().zip(expected) {
        let argument = if entry.argument.starts_with('<') {
            " notes.txt"
        } else {
            ""
        };
        for name in std::iter::once(&entry.name).chain(entry.aliases) {
            assert_eq!(command(&format!("/{name}{argument}")), expected, "{name}");
        }
    }
}

#[test]
fn a_line_is_a_command_only_when_it_starts_with_a_slash() {
    for message in ["", "help", "what does /help do?", " /help", "\n/quit"] {
        assert_eq!(parse(message), None, "{message:?}");
    }
    assert_eq!(command("/help"), Command::Help);
    assert_eq!(command("/help\n"), Command::Help);
    assert_eq!(command("/QUIT  "), Command::Quit);
    assert_eq!(command("/Exit"), Command::Quit);
    assert_eq!(command("/q"), Command::Quit);
    assert_eq!(command("/h"), Command::Help);
}

#[test]
fn an_unknown_command_names_the_one_it_resembles() {
    for (line, name, closest) in [
        ("/modle gpt-6.2-sol", "modle", Some("model")),
        ("/aproval yolo", "aproval", Some("approval")),
        ("/Hlep", "Hlep", Some("help")),
        ("/exti", "exti", Some("exit")),
        ("/he", "he", Some("help")),
        ("/qq", "qq", None),
        ("/usr/local/bin/tool is missing", "usr/local/bin/tool", None),
        ("/", "", None),
        ("/ help", "", None),
    ] {
        assert_eq!(
            error(line),
            SlashError::Unknown {
                name: name.to_owned(),
                closest,
            },
            "{line}"
        );
    }
    let mistyped = error("/modle");
    assert_eq!(mistyped.to_string(), "unknown command `/modle`");
    assert_eq!(
        mistyped.hint(),
        "did you mean `/model`? `/help` lists the commands"
    );
    assert_eq!(
        error("/usr/bin/env").hint(),
        "`/help` lists the commands; a message that starts with a slash needs a space before it"
    );
}

#[test]
fn a_model_is_one_id_or_left_out() {
    assert_eq!(command("/model"), Command::Model(None));
    assert_eq!(
        command("/model  claude-sonnet-5-5 "),
        Command::Model(Some("claude-sonnet-5-5".to_owned()))
    );
    // An id is sent as it is typed: providers tell cases apart.
    assert_eq!(
        command("/MODEL ft:GPT-5.4:acme"),
        Command::Model(Some("ft:GPT-5.4:acme".to_owned()))
    );
    let two = error("/model gpt 6");
    assert_eq!(
        two,
        SlashError::InvalidArgument {
            command: "model",
            given: "gpt 6".to_owned(),
            takes: "one model id".to_owned(),
        }
    );
    assert_eq!(two.to_string(), "`/model` does not take `gpt 6`");
    assert_eq!(two.hint(), "`/model` takes one model id");
}

#[test]
fn an_effort_and_an_approval_mode_are_values_of_their_settings() {
    assert_eq!(command("/effort"), Command::Effort(None));
    assert_eq!(command("/effort high"), Command::Effort(Some(Effort::High)));
    assert_eq!(command("/effort NONE"), Command::Effort(Some(Effort::None)));
    for &effort in Effort::ALL {
        assert_eq!(
            command(&format!("/effort {effort}")),
            Command::Effort(Some(effort))
        );
    }
    assert_eq!(command("/approval"), Command::Approval(None));
    for &mode in ApprovalMode::ALL {
        assert_eq!(
            command(&format!("/approval {mode}")),
            Command::Approval(Some(mode))
        );
    }

    // 3.x confirmed `effort set to bogus` and went on with `none`.
    let effort = error("/effort bogus");
    assert_eq!(effort.to_string(), "`/effort` does not take `bogus`");
    assert_eq!(
        effort.hint(),
        "`/effort` takes one of: none, minimal, low, medium, high, max"
    );
    assert_eq!(
        error("/approval auto"),
        SlashError::InvalidArgument {
            command: "approval",
            given: "auto".to_owned(),
            takes: "one of: plan, default, auto-edit, yolo".to_owned(),
        }
    );
    assert!(matches!(
        error("/approval yolo now"),
        SlashError::InvalidArgument { .. }
    ));
}

#[test]
fn a_path_is_the_rest_of_the_line_and_may_be_quoted() {
    for (line, path) in [
        ("/add src/main.rs", "src/main.rs"),
        ("/add   my notes.txt  ", "my notes.txt"),
        ("/add \"my notes.txt\"", "my notes.txt"),
        ("/add 'it''s here.txt'", "it''s here.txt"),
        // One quote is a character of the name.
        ("/add \"half", "\"half"),
        ("/add a \"b\" c", "a \"b\" c"),
    ] {
        assert_eq!(command(line), Command::Add(path.to_owned()), "{line}");
    }
    for line in ["/add", "/add   ", "/add \"\"", "/add ''"] {
        let missing = error(line);
        assert_eq!(
            missing,
            SlashError::MissingArgument {
                command: "add",
                usage: "/add <path>".to_owned(),
            },
            "{line}"
        );
        assert_eq!(missing.to_string(), "`/add` needs an argument");
        assert_eq!(missing.hint(), "usage: `/add <path>`");
    }
}

#[test]
fn a_session_is_saved_under_the_name_given_or_its_own() {
    assert_eq!(command("/save"), Command::Save(None));
    assert_eq!(command("/save \"\""), Command::Save(None));
    assert_eq!(
        command("/save bugfix"),
        Command::Save(Some("bugfix".to_owned()))
    );
    assert_eq!(
        command("/save 'parser rewrite'"),
        Command::Save(Some("parser rewrite".to_owned()))
    );
}

#[test]
fn a_command_without_an_argument_refuses_one() {
    for entry in CATALOG.iter().filter(|entry| entry.argument.is_empty()) {
        let line = format!("/{} now", entry.name);
        let refused = error(&line);
        assert_eq!(
            refused,
            SlashError::InvalidArgument {
                command: entry.name,
                given: "now".to_owned(),
                takes: "no argument".to_owned(),
            },
            "{line}"
        );
        assert_eq!(
            refused.hint(),
            format!("`/{}` takes no argument", entry.name)
        );
    }
    // Under an alias the error names the command, as help does.
    assert!(matches!(
        error("/q now"),
        SlashError::InvalidArgument {
            command: "quit",
            ..
        }
    ));
    // 3.x's `/revert <path>` reverted one file; the alias says what 4.0 takes.
    let revert = error("/revert src/main.rs");
    assert_eq!(
        revert,
        SlashError::InvalidArgument {
            command: "undo",
            given: "src/main.rs".to_owned(),
            takes: "no argument".to_owned(),
        }
    );
    assert_eq!(revert.hint(), "`/undo` takes no argument");
}

#[test]
fn a_bare_exit_leaves_in_either_front_end_and_a_sentence_with_it_does_not() {
    assert_eq!(command("exit"), Command::Quit);
    assert_eq!(command("  EXIT \n"), Command::Quit);
    assert!(parse("exit the loop early").is_none());
    assert!(parse("how do I exit vim").is_none());
}
