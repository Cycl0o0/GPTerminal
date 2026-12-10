use std::collections::BTreeSet;

use super::*;
use crate::events::testing::{system_info, tool};
use crate::toolbox::BUILTIN_TOOLS;

struct Given {
    system: SystemInfo,
    interpreter: Interpreter,
    tools: Vec<ToolDef>,
}

impl Given {
    fn tools(names: &[&str]) -> Given {
        Given {
            system: system_info(),
            interpreter: Interpreter::for_model(None),
            tools: names.iter().map(|name| tool(name)).collect(),
        }
    }

    fn every_tool() -> Given {
        Given::tools(&BUILTIN_TOOLS)
    }

    fn facts(&self, approval: ApprovalMode) -> Facts<'_> {
        Facts {
            system: &self.system,
            interpreter: &self.interpreter,
            tools: &self.tools,
            approval,
            memory: "",
            project: "",
        }
    }
}

#[test]
fn every_built_in_tool_has_a_note_and_no_note_is_for_a_tool_that_does_not_exist() {
    let noted: BTreeSet<&str> = TOOL_GROUPS
        .iter()
        .flat_map(|(_, notes)| notes.iter().map(|(tool, _)| *tool))
        .collect();
    let built_in: BTreeSet<&str> = BUILTIN_TOOLS.into_iter().collect();
    assert_eq!(noted, built_in);
    for (_, notes) in TOOL_GROUPS {
        for (tool, note) in *notes {
            assert!(note.starts_with(tool), "{note}");
        }
    }
}

#[test]
fn a_prompt_names_only_the_tools_that_are_offered() {
    let given = Given::tools(&["read_file", "search_text", "jira__create_issue"]);
    let prompt = chat(&given.facts(ApprovalMode::Default));

    assert!(prompt.contains("- Explore: read_file (offset and limit page through a large file), search_text (search file contents with a regular expression)."));
    assert!(prompt.contains("- From connected servers: jira__create_issue."));
    for absent in [
        "run_command",
        "write_file",
        "edit_file",
        "execute_code",
        "web_search",
        "save_memory",
        "list_directory",
    ] {
        assert!(!prompt.contains(absent), "{absent} is not offered");
    }
}

#[test]
fn a_prompt_without_tools_says_nothing_about_tools_or_approvals() {
    let given = Given::tools(&[]);
    for prompt in [
        chat(&given.facts(ApprovalMode::Default)),
        code(&given.facts(ApprovalMode::Yolo)),
        agent(&given.facts(ApprovalMode::Plan)),
    ] {
        assert!(!prompt.contains("Tools you can call"));
        assert!(!prompt.contains("What happens when you call a tool"));
        assert!(!prompt.contains("run_command"));
    }
}

#[test]
fn the_interpreter_that_runs_commands_is_named() {
    let given = Given::every_tool();
    let prompt = code(&given.facts(ApprovalMode::Default));
    let shell = given.interpreter.name();

    assert!(
        prompt.contains(&format!(
            "run_command hands its line to {shell} in the working directory."
        )),
        "{prompt}"
    );
    let syntax = match given.interpreter.dialect() {
        Dialect::Posix => "Write POSIX shell syntax",
        Dialect::PowerShell => "Write PowerShell syntax, not bash.",
        Dialect::Cmd => "Write cmd.exe syntax",
    };
    assert!(prompt.contains(syntax));
}

#[test]
fn each_approval_mode_is_described_by_what_it_does() {
    let given = Given::every_tool();
    let section = |mode| approval_section(&given.facts(mode));

    let plan = section(ApprovalMode::Plan);
    assert!(plan.contains("plan mode: nothing you do here changes anything"));
    assert!(!plan.contains("applied"));

    let default = section(ApprovalMode::Default);
    assert!(default.contains("Any other command is shown to the user"));
    assert!(default.contains("File writes and edits are shown to the user as a diff"));
    assert!(default.contains("execute_code shows the program to the user"));
    assert!(default.contains("Saving or deleting a memory waits for the user's approval."));

    let auto_edit = section(ApprovalMode::AutoEdit);
    assert!(
        auto_edit.contains(
            "File writes and edits are applied without asking, except to sensitive paths"
        )
    );
    assert!(auto_edit.contains("Any other command is shown to the user"));
    assert!(auto_edit.contains("Memory changes are applied without asking."));

    let yolo = section(ApprovalMode::Yolo);
    assert!(yolo.contains("run without asking the user"));
    assert!(!yolo.contains("approve"));

    // Whatever the mode, the policy's denials are final.
    for mode in ApprovalMode::ALL.iter().copied() {
        assert!(
            section(mode)
                .contains("A local safety policy refuses destructive commands in every mode.")
        );
    }
}

#[test]
fn the_approval_section_speaks_only_of_what_can_be_called() {
    let given = Given::tools(&["read_file", "write_file"]);
    let section = approval_section(&given.facts(ApprovalMode::Default));

    assert!(section.contains("File writes and edits"));
    assert!(!section.contains("command"));
    assert!(!section.contains("execute_code"));
    assert!(!section.contains("memory"));
}

#[test]
fn the_code_prompt_does_not_tell_a_read_only_session_to_edit() {
    let reading = Given::tools(&["read_file", "glob", "search_text", "run_command"]);
    let prompt = code(&reading.facts(ApprovalMode::Plan));
    assert!(prompt.contains("Investigate before answering."));
    assert!(!prompt.contains("edit_file"));
    assert!(!prompt.contains("write_file"));

    let writing = Given::every_tool();
    let prompt = code(&writing.facts(ApprovalMode::Default));
    assert!(prompt.contains("Never edit a file you have not read."));
    assert!(prompt.contains("under about 15000 characters"));
}

#[test]
fn the_agent_ends_by_answering_without_a_tool_call_not_by_a_marker() {
    let given = Given::every_tool();
    let prompt = agent(&given.facts(ApprovalMode::Default));

    assert!(prompt.starts_with(
        "You are GPTerminal Agent, an autonomous agent running in a terminal on TestOS 1.0."
    ));
    assert!(prompt.contains("A reply without a tool call ends the run."));
    assert!(!prompt.contains(DONE_MARKER));
    assert!(!prompt.contains("Linux"));
}

#[test]
fn memory_project_and_system_context_close_the_prompt_in_that_order() {
    let given = Given::every_tool();
    let facts = Facts {
        memory: "[Persistent Memory]\n- editor: helix\n",
        project: "Project context:\nWorking directory: /work/project\n",
        ..given.facts(ApprovalMode::Default)
    };
    let prompt = code(&facts);

    let memory = prompt.find("[Persistent Memory]").unwrap();
    let project = prompt.find("Project context:").unwrap();
    let system = prompt.find("[System Context]").unwrap();
    assert!(memory < project && project < system);
    assert!(prompt.ends_with("Working directory: /work/project"));
    assert!(!prompt.contains("\n\n\n"));

    // Chat and the agent have no project block.
    assert!(!chat(&given.facts(ApprovalMode::Default)).contains("Project context:"));
    assert!(chat(&given.facts(ApprovalMode::Default)).contains("Locale: en_US.UTF-8"));
}

#[test]
fn the_command_catalogue_covers_every_alias_exactly() {
    let described: BTreeSet<&str> = COMMAND_PURPOSES
        .iter()
        .map(|(subcommand, _)| *subcommand)
        .collect();
    let aliased: BTreeSet<&str> = ALIASES.iter().map(|alias| alias.subcommand).collect();
    assert_eq!(described, aliased);
    assert_eq!(described.len(), COMMAND_PURPOSES.len());

    let catalogue = command_catalogue();
    assert!(
        catalogue.contains("- gpterminal fix (alias: fuck): correct the last failed shell command")
    );
    assert!(catalogue.contains("- gpterminal learn (alias: gptlearn): "));
    assert!(catalogue.contains("- gpterminal init <shell>: "));
    assert_eq!(
        catalogue.lines().count(),
        1 + ALIASES.len() + PLAIN_COMMANDS.len()
    );
    assert!(catalogue.lines().all(|line| !line.ends_with(": ")));
}

#[test]
fn a_template_keeps_its_own_instructions_first() {
    let plain = Given::tools(&[]);
    assert_eq!(
        template(
            "You translate to {{lang}}.",
            &plain.facts(ApprovalMode::Default)
        ),
        format!(
            "You translate to {{{{lang}}}}.\n\n{}",
            plain.system.context_block()
        )
    );

    let with_tools = Given::tools(&["read_file"]);
    let prompt = template("Review the file.", &with_tools.facts(ApprovalMode::Plan));
    assert!(prompt.starts_with("Review the file.\n\nTools you can call:\n- Explore: read_file"));
    assert!(prompt.contains("plan mode"));
}

#[test]
fn a_plan_is_read_from_the_numbered_list_it_ends_with() {
    let text = "I looked around.\n\n\
        1. draft step\n\
        2. another draft\n\n\
        Here is the plan:\n\n\
        1. **Read the config**\n   - it lives in etc/\n   - note the port\n\
        2) Update `main.rs`\n\n\
        3. Run the tests\n\n\
        That is all. 4 files change.";

    let steps = parse_plan(text);

    let titles: Vec<&str> = steps.iter().map(|step| step.title.as_str()).collect();
    assert_eq!(
        titles,
        ["Read the config", "Update `main.rs`", "Run the tests"]
    );
    assert_eq!(steps[0].detail, "- it lives in etc/\n- note the port");
    assert_eq!(steps[2].detail, "");
    assert!(steps.iter().all(|step| step.status == PlanStatus::Pending));
}

#[test]
fn a_plan_without_a_list_is_one_step() {
    let steps = parse_plan("## Rename the module\nIt is one move.\nVersion 1.5 stays.\n");
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].title, "Rename the module");
    assert_eq!(steps[0].detail, "It is one move.\nVersion 1.5 stays.");

    assert!(parse_plan(" \n").is_empty());
}

#[test]
fn the_plan_request_names_the_objective_and_forbids_changes() {
    let request = plan_request("tidy the logs");
    assert!(request.starts_with("Objective: tidy the logs\n\n"));
    assert!(request.contains("change nothing yet"));
    assert!(request.contains("numbered list"));
}

#[test]
fn the_3x_marker_is_taken_out_and_the_summary_follows_it() {
    assert_eq!(
        summary_of("All done.\n[AGENT_DONE]\nCreated two files."),
        "Created two files."
    );
    assert_eq!(
        summary_of("  [AGENT_DONE] Fixed the build.\nTests pass."),
        "Fixed the build.\nTests pass."
    );
    // Only a line that starts with the marker counts: one quoted in the
    // text does not cut the summary in the middle of a sentence.
    assert_eq!(
        summary_of("I will write [AGENT_DONE] when done.\n[AGENT_DONE]\nIt is done."),
        "It is done."
    );
    // Nothing after the marker: the answer before it is the summary.
    assert_eq!(
        summary_of("Everything works.\n[AGENT_DONE]"),
        "Everything works."
    );
    assert_eq!(summary_of("No marker at all. "), "No marker at all.");
    assert_eq!(without_marker("Done.\n[AGENT_DONE]\n"), "Done.");
}
