//! The shell aliases GPTerminal installs, shared by `gpterminal init` (which
//! prints them for bash, zsh, fish and PowerShell) and by `gptsh` (which
//! defines them itself).

/// The executable every alias runs.
pub const BINARY: &str = "gpterminal";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShellAlias {
    pub name: &'static str,
    /// The subcommand of [`BINARY`] the alias stands for.
    pub subcommand: &'static str,
}

/// In the order 3.x printed them, followed by what 4.0 adds.
pub const ALIASES: [ShellAlias; 23] = [
    alias("fuck", "fix"),
    alias("gptchat", "chat"),
    alias("gptdo", "gptdo"),
    alias("gptrun", "run"),
    alias("gptedit", "edit"),
    alias("gptreview", "review"),
    alias("gptcommit", "commit"),
    alias("gptresume", "resume"),
    alias("gptexplaindiff", "explain-diff"),
    alias("gptsessions", "sessions"),
    alias("gpts2t", "s2t"),
    alias("gptt2s", "t2s"),
    alias("risk", "risk"),
    alias("vibe", "vibe"),
    alias("gptread", "read"),
    alias("gptimagine", "imagine"),
    alias("gptstats", "stats"),
    alias("gptagent", "agent"),
    alias("gptsuggest", "suggest"),
    alias("gptcode", "code"),
    alias("gpttranslate", "translate"),
    alias("gptshell", "shell"),
    alias("gptlearn", "learn"),
];

const fn alias(name: &'static str, subcommand: &'static str) -> ShellAlias {
    ShellAlias { name, subcommand }
}

/// The subcommand an alias name stands for.
pub fn subcommand_for(name: &str) -> Option<&'static str> {
    ALIASES
        .iter()
        .find(|alias| alias.name == name)
        .map(|alias| alias.subcommand)
}

/// Whether a command line starts with GPTerminal itself or one of its aliases.
/// `fix` uses this to skip its own invocations when it looks for the command
/// that failed.
///
/// The first word is compared without regard to letter case, a leading
/// directory or a trailing `.exe`: PowerShell completes to `gpterminal.exe`,
/// and its command names are case-insensitive.
pub fn is_own_command(line: &str) -> bool {
    let Some(first) = line.split_whitespace().next() else {
        return false;
    };
    let name = first.rsplit(['/', '\\']).next().unwrap_or(first);
    let name = name.to_ascii_lowercase();
    let name = name.strip_suffix(".exe").unwrap_or(&name);
    name == BINARY || subcommand_for(name).is_some()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn the_3x_aliases_keep_their_names_and_targets() {
        let expected = [
            ("fuck", "fix"),
            ("gptchat", "chat"),
            ("gptdo", "gptdo"),
            ("gptrun", "run"),
            ("gptedit", "edit"),
            ("gptreview", "review"),
            ("gptcommit", "commit"),
            ("gptresume", "resume"),
            ("gptexplaindiff", "explain-diff"),
            ("gptsessions", "sessions"),
            ("gpts2t", "s2t"),
            ("gptt2s", "t2s"),
            ("risk", "risk"),
            ("vibe", "vibe"),
            ("gptread", "read"),
            ("gptimagine", "imagine"),
            ("gptstats", "stats"),
            ("gptagent", "agent"),
            ("gptsuggest", "suggest"),
            ("gptcode", "code"),
            ("gpttranslate", "translate"),
            ("gptshell", "shell"),
        ];
        assert_eq!(expected.len(), 22);
        for (index, (name, subcommand)) in expected.into_iter().enumerate() {
            assert_eq!(ALIASES[index], ShellAlias { name, subcommand });
        }
        assert_eq!(subcommand_for("gptlearn"), Some("learn"));
        assert_eq!(subcommand_for("gptnothing"), None);
    }

    #[test]
    fn alias_names_are_unique() {
        let names: BTreeSet<_> = ALIASES.iter().map(|alias| alias.name).collect();
        assert_eq!(names.len(), ALIASES.len());
    }

    #[test]
    fn own_commands_are_recognised_by_their_first_word() {
        assert!(is_own_command("gpterminal fix"));
        assert!(is_own_command("  vibe list the files"));
        assert!(is_own_command("fuck"));
        assert!(is_own_command("gpterminal.exe fix"));
        assert!(is_own_command("GPTerminal fix"));
        assert!(is_own_command("GPTERMINAL.EXE"));
        assert!(is_own_command("./gpterminal chat hello"));
        assert!(is_own_command(r"C:\Tools\GPTerminal.exe fix"));
        assert!(is_own_command("GptChat hello"));
        assert!(!is_own_command("gpterminal-helper run"));
        assert!(!is_own_command("gpterminal.exe.bak"));
        assert!(!is_own_command("exe"));
        assert!(!is_own_command("git push"));
        assert!(!is_own_command("echo vibe"));
        assert!(!is_own_command(""));
    }
}
