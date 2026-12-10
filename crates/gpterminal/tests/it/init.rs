use gpterminal_core::integration::ALIASES;

use crate::support::{Sandbox, finish};

fn script(shell: &str) -> String {
    let sandbox = Sandbox::new();
    let run = finish(&mut sandbox.run(&["init", shell]));
    assert_eq!(run.code, Some(0), "{shell}: {}", run.stderr);
    assert_eq!(run.stderr, "", "{shell}");
    assert!(!sandbox.config_dir().exists(), "init writes nothing");
    run.stdout
}

#[test]
fn every_shell_gets_a_script_with_all_23_names() {
    for shell in ["bash", "zsh", "fish", "powershell"] {
        let text = script(shell);
        assert!(
            text.starts_with("# GPTerminal shell integration\n"),
            "{shell}"
        );
        assert!(
            !text.contains('\u{1b}'),
            "{shell}: escape codes in a script"
        );
        for alias in &ALIASES {
            assert!(
                text.contains(&format!(" {} ", alias.name))
                    || text.contains(&format!(" {}=", alias.name)),
                "{shell} does not define {}",
                alias.name
            );
            assert!(
                text.contains(&format!("gpterminal {}", alias.subcommand)),
                "{shell} does not run gpterminal {}",
                alias.subcommand
            );
        }
    }
    assert_eq!(script("pwsh"), script("powershell"));
}

#[test]
fn fish_functions_carry_the_commands_own_descriptions() {
    let text = script("fish");
    assert!(text.contains(
        "function gptchat --description 'GPTerminal: Open a chat, or ask one question'\n    gpterminal chat $argv\nend\n"
    ));
    assert!(text.contains(
        "function fuck --description 'GPTerminal: Repair the last command that failed'\n"
    ));
}

/// What the bash and zsh checks run: the binary is replaced by a function
/// that reports how it was called.
#[cfg(unix)]
mod in_a_real_shell {
    use std::path::Path;

    use gpterminal_exec::{Program, find_program};

    use super::script;

    const STAND_IN: &str = r#"gpterminal() { printf 'ran:%s|command=%s|status=%s\n' "$*" "${GPTERMINAL_LAST_COMMAND-unset}" "${GPTERMINAL_LAST_STATUS-unset}"; }
"#;

    /// Runs `body` in `shell` after the init script has been evaluated
    /// twice, as happens when an rc file is sourced again. It is evaluated
    /// the way the strictest startup file would: any command of it that
    /// fails ends the shell, and so does an unset variable.
    fn run(shell: &Path, flags: &[&str], name: &str, body: &str) -> String {
        let dir = tempfile::tempdir().expect("temporary directory");
        let init = dir.path().join("init");
        std::fs::write(&init, script(name)).expect("write the init script");
        let driver = dir.path().join("driver");
        let source = format!(
            "set -eu\n{STAND_IN}alias fuck='echo the-3x-alias'\neval \"$(cat '{init}')\"\neval \"$(cat '{init}')\"\nset +e\n{body}",
            init = init.display()
        );
        std::fs::write(&driver, source).expect("write the driver script");
        let output = Program::new(shell)
            .args(flags)
            .arg(&driver)
            .env("HISTFILE", dir.path().join("history"))
            .env_remove("PROMPT_COMMAND")
            .output_blocking()
            .expect("run the shell");
        assert!(output.success(), "{name} failed: {}", output.stderr_text());
        assert_eq!(output.stderr_text(), "", "{name} printed to stderr");
        output.stdout_text()
    }

    #[test]
    fn bash_evaluates_the_script_idempotently_and_hands_the_failure_to_fix() {
        let Some(bash) = find_program("bash") else {
            // Nothing to run the script with on this machine.
            return;
        };
        // The hook runs from PROMPT_COMMAND, which is not part of the
        // history; a leading space keeps the call out of it here too. The
        // first call stands for the prompt the shell shows before anything
        // is typed.
        let output = run(
            &bash,
            &["--norc", "--noprofile"],
            "bash",
            r#"HISTCONTROL=ignorespace
set -o history
echo "prompt_command=${PROMPT_COMMAND[*]}"
echo "exported=$(export -p | grep -c PROMPT_COMMAND)"
echo "shell=$GPTERMINAL_SHELL"
 _gpterminal_precmd
sh -c 'exit 3'
 _gpterminal_precmd
 echo "precmd_passes_the_status_on=$?"
 fuck --yes
true
 _gpterminal_precmd
 fuck
"#,
        );
        assert_eq!(
            output,
            "prompt_command=_gpterminal_precmd\n\
             exported=0\n\
             shell=bash\n\
             precmd_passes_the_status_on=3\n\
             ran:fix --yes|command=sh -c 'exit 3'|status=3\n\
             ran:fix|command=|status=0\n"
        );
    }

    #[test]
    fn bash_hands_fix_no_command_when_the_one_that_failed_is_not_in_the_history() {
        let Some(bash) = find_program("bash") else {
            return;
        };
        // A leading space keeps a command out of the history here, as it
        // does under the `ignoreboth` of Debian and Ubuntu. What `history 1`
        // then shows is an older command, one that did not fail.
        let output = run(
            &bash,
            &["--norc", "--noprofile"],
            "bash",
            r#"HISTCONTROL=ignorespace
set -o history
echo this-worked
 _gpterminal_precmd
 false
 _gpterminal_precmd
 fuck
set +o history
_gpterminal_precmd
sh -c 'exit 5'
_gpterminal_precmd
fuck
set -o history
 _gpterminal_precmd
sh -c 'exit 6'
 _gpterminal_precmd
 fuck
"#,
        );
        assert_eq!(
            output,
            "this-worked\n\
             ran:fix|command=|status=1\n\
             ran:fix|command=|status=5\n\
             ran:fix|command=sh -c 'exit 6'|status=6\n"
        );
    }

    #[test]
    fn a_failure_before_the_first_prompt_is_not_pinned_on_the_history() {
        let Some(bash) = find_program("bash") else {
            return;
        };
        // The newest entry at the first prompt comes from an earlier
        // session, or from the startup file: nothing typed here has failed.
        let output = run(
            &bash,
            &["--norc", "--noprofile"],
            "bash",
            r#"HISTCONTROL=ignorespace
set -o history
echo from-an-earlier-session
 (exit 7)
 _gpterminal_precmd
 fuck
"#,
        );
        assert_eq!(
            output,
            "from-an-earlier-session\nran:fix|command=|status=7\n"
        );
    }

    /// An interactive bash whose startup file puts `history -a` in front of
    /// the hook after the init line, as shared-history setups do. Each line
    /// of `typed` is read at a prompt of its own.
    fn interactive_bash(bash: &Path, prompt_command: &str, typed: &str) -> String {
        let dir = tempfile::tempdir().expect("temporary directory");
        let init = dir.path().join("init");
        std::fs::write(&init, script("bash")).expect("write the init script");
        let rc = dir.path().join("rc");
        std::fs::write(
            &rc,
            format!(
                "{STAND_IN}eval \"$(cat '{init}')\"\n{prompt_command}\n",
                init = init.display()
            ),
        )
        .expect("write the startup file");
        let output = Program::new(bash)
            .args(["--noprofile", "--rcfile"])
            .arg(&rc)
            .arg("-i")
            .env("HISTFILE", dir.path().join("history"))
            .env("PS1", "")
            .env_remove("PROMPT_COMMAND")
            .stdin(gpterminal_exec::Stdin::Bytes(typed.as_bytes().to_vec()))
            .output_blocking()
            .expect("run bash");
        output.stdout_text()
    }

    #[test]
    fn bash_hands_over_the_status_when_a_later_line_puts_a_command_in_front_of_the_hook() {
        let Some(bash) = find_program("bash") else {
            return;
        };
        let typed =
            "sh -c 'exit 3'\nfuck\ntrue\nsh -c 'exit 4'\nfuck\necho \"${PROMPT_COMMAND[*]}\"\n";
        assert_eq!(
            interactive_bash(
                &bash,
                r#"PROMPT_COMMAND="history -a; $PROMPT_COMMAND""#,
                typed
            ),
            "ran:fix|command=sh -c 'exit 3'|status=3\n\
             ran:fix|command=sh -c 'exit 4'|status=4\n\
             _gpterminal_precmd;history -a; :\n"
        );
        // At the first prompt the hook is not yet in front: what `$?` held
        // then was not the user's, so neither it nor a command is passed.
        assert_eq!(
            interactive_bash(
                &bash,
                r#"PROMPT_COMMAND="history -a; $PROMPT_COMMAND""#,
                "fuck\n"
            ),
            "ran:fix|command=|status=\n"
        );
    }

    #[test]
    fn bash_keeps_an_existing_prompt_command_in_either_form() {
        let Some(bash) = find_program("bash") else {
            return;
        };
        let dir = tempfile::tempdir().expect("temporary directory");
        let init = dir.path().join("init");
        std::fs::write(&init, script("bash")).expect("write the init script");
        let twice = format!(
            "eval \"$(cat '{init}')\"; eval \"$(cat '{init}')\"",
            init = init.display()
        );
        let run = |setup: &str| {
            let output = Program::new(&bash)
                .args(["--norc", "--noprofile", "-c"])
                .arg(format!("{setup}; {twice}; echo \"${{PROMPT_COMMAND[*]}}\""))
                .env("HISTFILE", dir.path().join("history"))
                .output_blocking()
                .expect("run bash");
            assert_eq!(output.stderr_text(), "");
            output.stdout_text()
        };
        assert_eq!(
            run("PROMPT_COMMAND='echo mine'"),
            "_gpterminal_precmd;echo mine\n"
        );
        assert_eq!(run("unset PROMPT_COMMAND; set -eu"), "_gpterminal_precmd\n");
    }

    #[test]
    fn zsh_registers_its_hooks_once_and_replaces_the_3x_alias() {
        let Some(zsh) = find_program("zsh") else {
            return;
        };
        // zsh calls `precmd` itself before a prompt; a script stands in for
        // that by assigning what `preexec` recorded and calling the hook
        // from inside a function, which `preexec` does not see.
        let output = run(
            &zsh,
            &["-f"],
            "zsh",
            r#"echo "precmd=${(j:,:)precmd_functions} preexec=${(j:,:)preexec_functions}"
echo "shell=$GPTERMINAL_SHELL"
whence -w fuck
after() { _gpterminal_running="$1"; (exit "$2"); _gpterminal_precmd; }
after 'ls /nonexistent-gpterminal-test' 1
fuck --yes
after 'true' 0
fuck
"#,
        );
        assert_eq!(
            output,
            "precmd=_gpterminal_precmd preexec=_gpterminal_preexec\n\
             shell=zsh\n\
             fuck: function\n\
             ran:fix --yes|command=ls /nonexistent-gpterminal-test|status=1\n\
             ran:fix|command=true|status=0\n"
        );
    }

    #[test]
    fn zsh_leaves_shared_history_alone() {
        let Some(zsh) = find_program("zsh") else {
            return;
        };
        let state = |flags: &[&str]| {
            run(
                &zsh,
                flags,
                "zsh",
                "[[ -o incappendhistory ]] && echo incremental || echo untouched\n",
            )
        };
        assert_eq!(state(&["-f"]), "incremental\n");
        assert_eq!(state(&["-f", "-o", "sharehistory"]), "untouched\n");
    }
}
