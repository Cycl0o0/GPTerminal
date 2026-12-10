use crate::support::{Sandbox, finish};

#[test]
fn a_completion_script_is_generated_for_every_shell() {
    let sandbox = Sandbox::new();
    let marks = [
        ("bash", "complete -F _gpterminal"),
        ("zsh", "#compdef gpterminal"),
        ("fish", "complete -c gpterminal"),
        (
            "powershell",
            "Register-ArgumentCompleter -Native -CommandName 'gpterminal'",
        ),
    ];
    for (shell, mark) in marks {
        let run = finish(&mut sandbox.run(&["completion", shell]));
        assert_eq!(run.code, Some(0), "{shell}");
        assert_eq!(run.stderr, "", "{shell}");
        assert!(run.stdout.contains(mark), "{shell}: no {mark:?}");
        assert!(run.stdout.contains("explain-diff"), "{shell}");
    }
}

#[test]
fn a_script_completes_the_templates_and_nothing_that_help_hides() {
    let sandbox = Sandbox::new();
    sandbox.write_template(
        "tldr.yaml",
        "description: Summarise\nvariables:\n  length: short\n",
    );
    // A built-in command has this name: the template is run by name only.
    sandbox.write_template("chat.yaml", "description: Not the chat\n");

    for shell in ["bash", "zsh", "fish", "powershell"] {
        let script = finish(&mut sandbox.run(&["completion", shell])).stdout;
        assert!(script.contains("tldr"), "{shell}: no template");
        assert!(script.contains("var-length"), "{shell}: no template option");
        assert!(
            script.contains("Not the chat") || shell == "bash",
            "{shell}"
        );
        for hidden in ["__complete", "set-key", "set-openclaw-password"] {
            assert!(!script.contains(hidden), "{shell} offers {hidden}");
        }
    }

    let bash = finish(&mut sandbox.run(&["completion", "bash"])).stdout;
    assert!(
        bash.contains("gpterminal__subcmd__template__subcmd__run__subcmd__chat"),
        "no entry for the template behind `template run`"
    );
    // A switch is completed as a switch, though it may carry a value when
    // a line is read: no script offers `true` and `false` after `--yes`.
    assert!(!bash.contains("--yes)"), "bash completes a value for --yes");
    let zsh = finish(&mut sandbox.run(&["completion", "zsh"])).stdout;
    assert!(zsh.contains("'--yes["), "zsh does not know --yes");
    assert!(!zsh.contains("'--yes=["), "zsh completes a value for --yes");
}

#[test]
fn the_3x_completion_entry_points_still_complete_command_names() {
    let sandbox = Sandbox::new();
    sandbox.write_template("explain.yaml", "description: Explain a concept simply\n");

    let run = finish(&mut sandbox.run(&["__complete", "ex"]));
    assert_eq!(run.code, Some(0));
    assert_eq!(
        run.stdout,
        "explain-diff\tExplain the git diff in plain language\nexplain\tExplain a concept simply\n:4\n"
    );
    assert_eq!(
        run.stderr,
        "Completion ended with directive: ShellCompDirectiveNoFileComp\n"
    );

    let bare = finish(&mut sandbox.run(&["__completeNoDesc", "config", "se"]));
    assert_eq!(bare.stdout, "set\n:4\n");

    // The words are data: an option among them is not an option of ours.
    let after_option = finish(&mut sandbox.run(&["__complete", "--model", "x", "sessions", "re"]));
    assert_eq!(
        after_option.stdout,
        "rename\tGive a session another name\n:4\n"
    );

    let files = finish(&mut sandbox.run(&["__complete", "read", ""]));
    assert_eq!(files.stdout, ":0\n");
    assert_eq!(
        files.stderr,
        "Completion ended with directive: ShellCompDirectiveDefault\n"
    );
}
