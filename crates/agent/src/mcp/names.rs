//! The names MCP tools are offered under.
//!
//! A tool keeps the name its server gave it whenever a provider would accept
//! that name and nothing else has it. The first to claim a name keeps it;
//! whoever comes later is offered as `<server>__<tool>`.

use std::collections::HashSet;

/// The longest function name OpenAI accepts, the shortest limit of the
/// providers.
const MAX_NAME_CHARS: usize = 64;

/// Hands out names that are unique among everything it was told about.
pub(super) struct Names {
    taken: HashSet<String>,
}

impl Names {
    /// `reserved` are the names no MCP tool may take.
    pub(super) fn new(reserved: &[&str]) -> Self {
        Names {
            taken: reserved.iter().map(|name| (*name).to_owned()).collect(),
        }
    }

    /// The name `tool` of `server` is offered under.
    pub(super) fn assign(&mut self, server: &str, tool: &str) -> String {
        let bare = acceptable(tool);
        if self.taken.insert(bare.clone()) {
            return bare;
        }
        let qualified = acceptable(&format!("{}__{bare}", acceptable(server)));
        if self.taken.insert(qualified.clone()) {
            return qualified;
        }
        // Two long names can be cut to the same 64 characters, and two
        // servers can differ only in characters that were replaced.
        let mut number = 2_usize;
        loop {
            let suffix = format!("_{number}");
            let room = MAX_NAME_CHARS - suffix.len();
            let numbered = format!("{}{suffix}", &qualified[..qualified.len().min(room)]);
            if self.taken.insert(numbered.clone()) {
                return numbered;
            }
            number += 1;
        }
    }
}

/// `name` as every provider accepts it: letters, digits, `_` and `-`, at
/// most 64 of them, starting with a letter or `_`. The result is ASCII.
fn acceptable(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if !out.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
        out.insert(0, '_');
    }
    out.truncate(MAX_NAME_CHARS);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_acceptable_name_is_kept_as_it_is() {
        let mut names = Names::new(&[]);
        assert_eq!(names.assign("github", "create_issue"), "create_issue");
        assert_eq!(names.assign("github", "list-PRs_2"), "list-PRs_2");
    }

    #[test]
    fn characters_a_provider_rejects_are_replaced() {
        let mut names = Names::new(&[]);
        assert_eq!(names.assign("s", "files.read/all"), "files_read_all");
        assert_eq!(names.assign("s", "été"), "_t_");
        assert_eq!(names.assign("s", "9lives"), "_9lives");
        assert_eq!(names.assign("s", "-dash"), "_-dash");
        assert_eq!(names.assign("s", ""), "_");
    }

    #[test]
    fn a_long_name_is_cut_to_sixty_four_characters() {
        let mut names = Names::new(&[]);
        let name = names.assign("s", &"a".repeat(200));
        assert_eq!(name, "a".repeat(64));
    }

    #[test]
    fn a_built_in_name_goes_to_the_built_in() {
        let mut names = Names::new(&["read_file", "write_file"]);
        assert_eq!(
            names.assign("filesystem", "read_file"),
            "filesystem__read_file"
        );
        assert_eq!(names.assign("filesystem", "move_file"), "move_file");
    }

    #[test]
    fn the_first_server_keeps_the_bare_name_and_later_ones_are_qualified() {
        let mut names = Names::new(&[]);
        assert_eq!(names.assign("alpha", "search"), "search");
        assert_eq!(names.assign("beta", "search"), "beta__search");
        assert_eq!(names.assign("my.server", "search"), "my_server__search");
    }

    #[test]
    fn names_that_still_collide_are_numbered() {
        let mut names = Names::new(&[]);
        assert_eq!(names.assign("a", "x.y"), "x_y");
        assert_eq!(names.assign("a", "x/y"), "a__x_y");
        assert_eq!(names.assign("a", "x y"), "a__x_y_2");
        assert_eq!(names.assign("a", "x:y"), "a__x_y_3");
    }

    #[test]
    fn a_numbered_name_still_fits() {
        let mut names = Names::new(&[]);
        let long = "t".repeat(80);
        assert_eq!(names.assign("server", &long), "t".repeat(64));
        let qualified = names.assign("server", &long);
        assert_eq!(qualified, format!("server__{}", "t".repeat(56)));
        let numbered = names.assign("server", &long);
        assert_eq!(numbered, format!("server__{}_2", "t".repeat(54)));
        assert_eq!(numbered.len(), 64);
    }

    #[test]
    fn every_name_handed_out_is_unique_and_well_formed() {
        let mut names = Names::new(&["glob"]);
        let mut seen = HashSet::new();
        for server in ["one", "two", "three"] {
            for tool in ["glob", "a b", "a.b", "a_b", "", "ünï"] {
                let name = names.assign(server, tool);
                assert!(name.len() <= 64 && !name.is_empty(), "{name}");
                assert!(
                    name.chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
                    "{name}"
                );
                assert!(seen.insert(name.clone()), "{name} was handed out twice");
            }
        }
        assert!(!seen.contains("glob"));
    }
}
