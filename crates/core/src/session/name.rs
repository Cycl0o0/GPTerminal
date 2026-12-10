//! From the name a user types to the name a session is stored under.

use super::SessionError;

/// The 3.x rule, unchanged so that `resume <name>` keeps finding the files
/// 3.x wrote: trim, turn every run of characters outside `[a-zA-Z0-9._-]`
/// into one `_`, then drop leading and trailing `.`, `_` and `-`. The
/// result is empty for a name with nothing usable in it.
pub fn normalize_name(name: &str) -> String {
    let mut stored = String::with_capacity(name.len());
    let mut in_run = false;
    for c in name.trim().chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
            stored.push(c);
            in_run = false;
        } else if !in_run {
            stored.push('_');
            in_run = true;
        }
    }
    stored.trim_matches(['.', '_', '-']).to_string()
}

/// The name `name` is stored under, or why it cannot be stored. Callers
/// that echo a name back to the user compare the result with what was
/// typed: the mapping is lossy (`my chat!!` is `my_chat`) and 3.x never
/// said so.
pub fn stored_name(name: &str) -> Result<String, SessionError> {
    let stored = normalize_name(name);
    if stored.is_empty() {
        return Err(SessionError::EmptyName);
    }
    // Elsewhere these are ordinary file names, and sessions 3.x saved under
    // them must stay reachable.
    if cfg!(windows) && is_windows_device(&stored) {
        return Err(SessionError::ReservedName { name: stored });
    }
    Ok(stored)
}

/// Whether Windows would open a device instead of a file of this name:
/// `NUL`, `con.txt`, `COM1.anything`.
fn is_windows_device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default();
    let stem = stem.to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.ends_with(|c: char| c.is_ascii_digit() && c != '0'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_map_exactly_as_in_3x() {
        assert_eq!(normalize_name("my chat!!"), "my_chat");
        assert_eq!(normalize_name("../../evil"), "evil");
        assert_eq!(normalize_name("  deploy-plan  "), "deploy-plan");
        assert_eq!(normalize_name("proj A"), "proj_A");
        assert_eq!(normalize_name("proj/A"), "proj_A");
        assert_eq!(normalize_name("proj_A"), "proj_A");
        assert_eq!(normalize_name("a  \t b"), "a_b");
        assert_eq!(normalize_name("v1.2-rc_3"), "v1.2-rc_3");
        assert_eq!(normalize_name("-._x_.-"), "x");
        assert_eq!(normalize_name("séance"), "s_ance");
        assert_eq!(normalize_name("日本語"), "");
        assert_eq!(normalize_name("..."), "");
        assert_eq!(normalize_name(""), "");
    }

    #[test]
    fn a_name_with_nothing_usable_is_refused() {
        for name in ["", "   ", "...", "///", "日本語"] {
            assert!(matches!(stored_name(name), Err(SessionError::EmptyName)));
        }
        assert_eq!(stored_name("my chat!!").unwrap(), "my_chat");
        assert_eq!(
            SessionError::EmptyName.to_string(),
            "session name cannot be empty"
        );
    }

    #[test]
    fn windows_device_names_are_recognised() {
        for name in ["con", "NUL", "aux.json", "PRN.txt", "COM1", "lpt9.session"] {
            assert!(is_windows_device(name), "{name}");
        }
        for name in ["console", "com0", "com10", "nul_", "null", "lpt", "a.con"] {
            assert!(!is_windows_device(name), "{name}");
        }
        // 3.x sessions with these names stay reachable where they are
        // ordinary files.
        assert_eq!(stored_name("nul").is_err(), cfg!(windows));
    }
}
