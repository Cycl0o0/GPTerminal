use std::process::ExitCode;

use clap_complete::Shell;
use gpterminal_core::integration;
use gpterminal_ui::Term;

use crate::cli::completion::CompletionArgs;
use crate::cli::init::ShellKind;

/// The completion script for `shell`, generated from the command tree
/// without the commands that help does not show.
pub fn script(shell: ShellKind, tree: &clap::Command) -> Vec<u8> {
    let generator = match shell {
        ShellKind::Bash => Shell::Bash,
        ShellKind::Zsh => Shell::Zsh,
        ShellKind::Fish => Shell::Fish,
        ShellKind::PowerShell => Shell::PowerShell,
    };
    let mut script = Vec::new();
    clap_complete::generate(
        generator,
        &mut visible_part(tree),
        integration::BINARY,
        &mut script,
    );
    script
}

/// A copy of `command`, which must not have been built yet, holding what a
/// shell needs to complete it and none of its hidden subcommands. clap's
/// generators offer every subcommand, hidden or not, and a tree cannot have
/// one taken out; so the 3.x `set-*` commands and the entry points of old
/// completion scripts would turn up at every Tab.
fn visible_part(command: &clap::Command) -> clap::Command {
    let mut copy = clap::Command::new(command.get_name().to_string())
        .visible_aliases(
            command
                .get_visible_aliases()
                .map(str::to_string)
                .collect::<Vec<_>>(),
        )
        .disable_help_flag(command.is_disable_help_flag_set())
        .disable_help_subcommand(command.is_disable_help_subcommand_set())
        .args(command.get_arguments().cloned())
        .subcommands(
            command
                .get_subcommands()
                .filter(|subcommand| !subcommand.is_hide_set())
                .map(visible_part),
        );
    if let Some(about) = command.get_about() {
        copy = copy.about(about.clone());
    }
    if let Some(version) = command.get_version() {
        copy = copy.version(version.to_string());
    }
    copy
}

pub fn run(term: &Term, tree: &clap::Command, args: &CompletionArgs) -> anyhow::Result<ExitCode> {
    term.out().raw_bytes(&script(args.shell, tree))?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use clap::{CommandFactory as _, ValueEnum as _};

    use super::*;
    use crate::cli::Cli;

    #[test]
    fn the_copy_keeps_names_aliases_options_and_descriptions() {
        let tree = Cli::command();
        let copy = visible_part(&tree);
        assert_eq!(copy.get_version(), tree.get_version());
        let visible: Vec<&str> = tree
            .get_subcommands()
            .filter(|command| !command.is_hide_set())
            .map(clap::Command::get_name)
            .collect();
        let copied: Vec<&str> = copy
            .get_subcommands()
            .map(clap::Command::get_name)
            .collect();
        assert_eq!(copied, visible);

        let fix = copy.find_subcommand("fuck").expect("fix by its alias");
        assert_eq!(fix.get_name(), "fix");
        assert_eq!(
            fix.get_about().map(ToString::to_string),
            tree.find_subcommand("fix")
                .and_then(clap::Command::get_about)
                .map(ToString::to_string)
        );
        let options = |command: &clap::Command| -> Vec<String> {
            command
                .get_arguments()
                .filter_map(|arg| arg.get_long().map(str::to_string))
                .collect()
        };
        for name in ["agent", "s2t", "config"] {
            let original = tree.find_subcommand(name).expect(name);
            assert_eq!(
                options(copy.find_subcommand(name).expect(name)),
                options(original)
            );
        }
        // `suggest` shows no help flag, and its copy offers none.
        assert!(
            copy.find_subcommand("suggest")
                .expect("suggest")
                .is_disable_help_flag_set()
        );
    }

    #[test]
    fn no_script_offers_a_hidden_command() {
        let tree = Cli::command();
        for &shell in ShellKind::value_variants() {
            let script = String::from_utf8(script(shell, &tree)).expect("a script is text");
            assert!(script.contains("explain-diff"), "{shell:?}");
            assert!(script.contains("gptlearn"), "{shell:?}");
            for hidden in ["__complete", "set-key", "set-openclaw-password"] {
                assert!(!script.contains(hidden), "{shell:?} offers {hidden}");
            }
        }
    }
}
