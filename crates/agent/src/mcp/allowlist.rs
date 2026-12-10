//! Which commands may start an MCP server.
//!
//! The list comes from `GPTERMINAL_MCP_ALLOWLIST` and the `mcp_allowlist`
//! setting together. Entries and commands are compared by file name, as 3.x
//! compared them: `npx` allows `/usr/local/bin/npx`, and `/opt/bin/npx` in
//! the list allows a plain `npx`. An empty list allows every command.

use std::path::Path;

/// A server command the allowlist does not name.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("mcp: server command not allowed: \"{base}\" (allow it via GPTERMINAL_MCP_ALLOWLIST)")]
pub struct NotAllowed {
    /// The file name of the refused command.
    pub base: String,
}

/// Checks `command` against `allowlist`.
pub fn check(allowlist: &[String], command: &str) -> Result<(), NotAllowed> {
    if allowlist.is_empty() {
        return Ok(());
    }
    let base = file_name(command);
    if allowlist
        .iter()
        .any(|entry| same_file_name(file_name(entry), base))
    {
        Ok(())
    } else {
        Err(NotAllowed {
            base: base.to_owned(),
        })
    }
}

fn file_name(command: &str) -> &str {
    let command = command.trim();
    Path::new(command)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(command)
}

/// File names on Windows do not differ by case.
fn same_file_name(entry: &str, command: &str) -> bool {
    if cfg!(windows) {
        entry.eq_ignore_ascii_case(command)
    } else {
        entry == command
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(entries: &[&str]) -> Vec<String> {
        entries.iter().map(|entry| (*entry).to_owned()).collect()
    }

    #[test]
    fn an_empty_list_allows_every_command() {
        assert_eq!(check(&[], "/usr/bin/anything"), Ok(()));
    }

    #[test]
    fn a_listed_name_allows_the_command_wherever_it_lives() {
        let allowed = list(&["npx", "uvx"]);
        assert_eq!(check(&allowed, "/usr/local/bin/npx"), Ok(()));
        assert_eq!(check(&allowed, "uvx"), Ok(()));
    }

    #[test]
    fn a_listed_path_allows_by_its_file_name() {
        assert_eq!(check(&list(&["/opt/tools/npx"]), "npx"), Ok(()));
    }

    #[test]
    fn a_command_that_is_not_listed_is_refused_by_name() {
        let refused = check(&list(&["npx", "uvx"]), "/bin/bash").unwrap_err();
        assert_eq!(refused.base, "bash");
        assert_eq!(
            refused.to_string(),
            "mcp: server command not allowed: \"bash\" (allow it via GPTERMINAL_MCP_ALLOWLIST)"
        );
    }

    #[test]
    fn a_longer_name_does_not_pass_for_a_listed_one() {
        let allowed = list(&["npx"]);
        assert!(check(&allowed, "npx-evil").is_err());
        assert!(check(&allowed, "np").is_err());
    }

    #[cfg(not(windows))]
    #[test]
    fn names_differ_by_case_where_the_file_system_tells_them_apart() {
        assert!(check(&list(&["npx"]), "NPX").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn names_do_not_differ_by_case_on_windows() {
        assert_eq!(check(&list(&["npx.cmd"]), r"C:\Tools\NPX.CMD"), Ok(()));
    }
}
