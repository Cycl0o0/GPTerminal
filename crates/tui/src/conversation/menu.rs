//! The list above the input box: slash commands as they are typed, the
//! values a command takes, and workspace paths after `@`.

use std::ops::Range;
use std::path::Path;

use gpterminal_agent::slash::CATALOG;
use gpterminal_core::settings::{ApprovalMode, Effort};
use gpterminal_exec::Workspace;

/// Rows of the list on screen; longer lists scroll with the selection.
pub(crate) const MENU_ROWS: usize = 6;

/// Paths offered for one prefix. A directory with more entries than this is
/// narrowed by typing.
const PATH_LIMIT: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Commands,
    Values,
    Paths,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Item {
    /// What goes into the input box.
    pub(crate) insert: String,
    pub(crate) label: String,
    pub(crate) detail: String,
    /// Enter on the item sends the line: nothing is left to type.
    pub(crate) runs: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Menu {
    pub(crate) kind: Kind,
    pub(crate) items: Vec<Item>,
    pub(crate) selected: usize,
    /// The part of the input the chosen item replaces.
    pub(crate) replaces: Range<usize>,
}

impl Menu {
    /// The list as it stands while the paths for a changed word are being
    /// looked up: what still starts with `partial`, aimed at the word as it
    /// is now. `None` when nothing is left of it.
    pub(crate) fn narrowed(mut self, partial: &str, replaces: Range<usize>) -> Option<Menu> {
        let selected = self.items[self.selected].label.clone();
        self.items.retain(|item| item.label.starts_with(partial));
        if self.items.is_empty() {
            return None;
        }
        self.selected = self
            .items
            .iter()
            .position(|item| item.label == selected)
            .unwrap_or(0);
        self.replaces = replaces;
        Some(self)
    }

    /// Whether the list is for the word the cursor is in now. The input can
    /// change under a list that waits for the file system.
    pub(crate) fn fits(&self, text: &str, cursor: usize) -> bool {
        match wanted(text, cursor) {
            Wanted::Nothing => false,
            Wanted::Menu(current) => current.kind == self.kind && current.replaces == self.replaces,
            Wanted::Paths { replaces, .. } => self.kind == Kind::Paths && replaces == self.replaces,
        }
    }

    pub(crate) fn select_previous(&mut self) {
        self.selected = self.selected.checked_sub(1).unwrap_or(self.items.len() - 1);
    }

    pub(crate) fn select_next(&mut self) {
        self.selected = (self.selected + 1) % self.items.len();
    }

    /// The items on screen and which of them is selected.
    pub(crate) fn shown(&self, rows: usize) -> (&[Item], usize) {
        let rows = rows.clamp(1, self.items.len());
        let first = (self.selected + 1).saturating_sub(rows);
        (&self.items[first..first + rows], self.selected - first)
    }
}

/// What the input calls for at the cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Wanted {
    Nothing,
    Menu(Menu),
    /// The paths that start with `partial`, which only the file system
    /// knows.
    Paths {
        partial: String,
        replaces: Range<usize>,
        /// The word is part of a message, where white space ends it: a path
        /// with a space in it is written with a backslash before the space.
        escaped: bool,
    },
}

pub(crate) fn wanted(text: &str, cursor: usize) -> Wanted {
    if let Some(line) = text.strip_prefix('/')
        && !text.contains('\n')
    {
        let word_end = 1 + line.find(char::is_whitespace).unwrap_or(line.len());
        let word = text[1..word_end].to_ascii_lowercase();
        if cursor <= word_end {
            return commands(&word, 0..word_end);
        }
        let argument_start =
            word_end + (text[word_end..].len() - text[word_end..].trim_start().len());
        let argument = &text[argument_start..];
        if cursor < argument_start {
            return Wanted::Nothing;
        }
        return match word.as_str() {
            "effort" => values(argument, Effort::NAMES, argument_start..text.len()),
            "approval" => values(argument, ApprovalMode::NAMES, argument_start..text.len()),
            // The rest of the line is the path, spaces and all.
            "add" => Wanted::Paths {
                partial: argument.to_owned(),
                replaces: argument_start..text.len(),
                escaped: false,
            },
            _ => Wanted::Nothing,
        };
    }
    let word = word_at(text, cursor);
    match text[word.clone()].strip_prefix('@') {
        Some(partial) => Wanted::Paths {
            partial: unescaped(partial),
            replaces: word.start + 1..word.end,
            escaped: true,
        },
        None => Wanted::Nothing,
    }
}

/// The word of a message the cursor is in or directly behind. White space
/// ends a word unless a backslash stands before it.
fn word_at(text: &str, cursor: usize) -> Range<usize> {
    let mut start = 0;
    let mut previous = None;
    for (index, character) in text[..cursor].char_indices() {
        if character.is_whitespace() && previous != Some('\\') {
            start = index + character.len_utf8();
        }
        previous = Some(character);
    }
    let mut end = text.len();
    for (index, character) in text[cursor..].char_indices() {
        if character.is_whitespace() && previous != Some('\\') {
            end = cursor + index;
            break;
        }
        previous = Some(character);
    }
    start..end
}

/// A path as it is written in a message: a backslash before each white
/// space character, so that the path stays one word.
fn escaped(path: &str) -> String {
    let mut written = String::with_capacity(path.len());
    for character in path.chars() {
        if character.is_whitespace() {
            written.push('\\');
        }
        written.push(character);
    }
    written
}

/// The path a word of a message stands for: [`escaped`] undone.
fn unescaped(word: &str) -> String {
    let mut path = String::with_capacity(word.len());
    let mut characters = word.chars().peekable();
    while let Some(character) = characters.next() {
        if character == '\\' && characters.peek().is_some_and(|next| next.is_whitespace()) {
            continue;
        }
        path.push(character);
    }
    path
}

fn commands(prefix: &str, replaces: Range<usize>) -> Wanted {
    let items: Vec<Item> = CATALOG
        .iter()
        .filter(|entry| {
            entry.name.starts_with(prefix)
                || (!prefix.is_empty()
                    && entry.aliases.iter().any(|alias| alias.starts_with(prefix)))
        })
        .map(|entry| Item {
            insert: format!("/{}", entry.name),
            label: entry.usage(),
            detail: entry.summary.to_owned(),
            runs: !entry.argument.starts_with('<'),
        })
        .collect();
    if items.is_empty() {
        return Wanted::Nothing;
    }
    Wanted::Menu(Menu {
        kind: Kind::Commands,
        items,
        selected: 0,
        replaces,
    })
}

fn values(argument: &str, names: &[&str], replaces: Range<usize>) -> Wanted {
    let typed = argument.to_ascii_lowercase();
    let items: Vec<Item> = names
        .iter()
        .filter(|name| name.starts_with(&typed))
        .map(|name| Item {
            insert: (*name).to_owned(),
            label: (*name).to_owned(),
            detail: String::new(),
            runs: true,
        })
        .collect();
    if items.is_empty() {
        return Wanted::Nothing;
    }
    Wanted::Menu(Menu {
        kind: Kind::Values,
        items,
        selected: 0,
        replaces,
    })
}

/// The list for the paths the file system gave for a prefix. With
/// `in_message` they go into the input as a message writes them; otherwise
/// the path is the whole argument of `/add`, and a file completes the line.
pub(crate) fn paths(
    matches: Vec<String>,
    replaces: Range<usize>,
    in_message: bool,
) -> Option<Menu> {
    if matches.is_empty() {
        return None;
    }
    Some(Menu {
        kind: Kind::Paths,
        items: matches
            .into_iter()
            .map(|path| Item {
                insert: if in_message {
                    escaped(&path)
                } else {
                    path.clone()
                },
                detail: String::new(),
                runs: !in_message && !path.ends_with('/'),
                label: path,
            })
            .collect(),
        selected: 0,
        replaces,
    })
}

/// The entries of the workspace whose path starts with `partial`, as paths
/// from `root`; a directory ends in a slash. Nothing outside the workspace
/// is listed, and hidden entries only once a dot is typed.
pub(crate) fn matching_paths(root: &Path, partial: &str) -> Vec<String> {
    let (parent, prefix) = match partial.rfind('/') {
        Some(slash) => partial.split_at(slash + 1),
        None => ("", partial),
    };
    let Ok(workspace) = Workspace::new(root) else {
        return Vec::new();
    };
    let Ok(directory) = workspace.resolve(root, if parent.is_empty() { "." } else { parent })
    else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut matches: Vec<String> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            if !name.starts_with(prefix) || (name.starts_with('.') && !prefix.starts_with('.')) {
                return None;
            }
            let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
            Some(format!("{parent}{name}{}", if is_dir { "/" } else { "" }))
        })
        .collect();
    matches.sort();
    matches.truncate(PATH_LIMIT);
    matches
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(wanted: &Wanted) -> Vec<&str> {
        match wanted {
            Wanted::Menu(menu) => menu.items.iter().map(|item| item.label.as_str()).collect(),
            _ => Vec::new(),
        }
    }

    #[test]
    fn a_slash_lists_every_command_and_typing_narrows_the_list() {
        let all = wanted("/", 1);
        assert_eq!(labels(&all).len(), CATALOG.len());
        assert_eq!(labels(&all)[0], "/help");

        assert_eq!(labels(&wanted("/co", 3)), ["/compact", "/copy"]);
        assert_eq!(labels(&wanted("/MO", 3)), ["/model [id]"]);
        assert_eq!(wanted("/zzz", 4), Wanted::Nothing);
    }

    #[test]
    fn an_alias_from_3x_finds_its_command() {
        assert_eq!(labels(&wanted("/ex", 3)), ["/quit"]);
        let Wanted::Menu(menu) = wanted("/q", 2) else {
            panic!("no list for /q");
        };
        assert_eq!(menu.items[0].insert, "/quit");
        assert!(menu.items[0].runs);
        assert_eq!(menu.replaces, 0..2);
    }

    #[test]
    fn a_command_that_needs_an_argument_is_completed_not_run() {
        let Wanted::Menu(menu) = wanted("/ad", 3) else {
            panic!("no list for /ad");
        };
        assert_eq!(menu.items[0].label, "/add <path>");
        assert!(!menu.items[0].runs);
    }

    #[test]
    fn effort_and_approval_offer_their_values() {
        assert_eq!(
            labels(&wanted("/approval ", 10)),
            ["plan", "default", "auto-edit", "yolo"]
        );
        let Wanted::Menu(menu) = wanted("/effort h", 9) else {
            panic!("no list for /effort h");
        };
        assert_eq!(labels(&Wanted::Menu(menu.clone())), ["high"]);
        assert_eq!(menu.replaces, 8..9);
        assert_eq!(wanted("/effort bogus", 13), Wanted::Nothing);
        assert_eq!(wanted("/model ", 7), Wanted::Nothing);
    }

    #[test]
    fn an_at_sign_asks_for_the_paths_under_the_cursor() {
        assert_eq!(
            wanted("read @src/ma please", 12),
            Wanted::Paths {
                partial: "src/ma".into(),
                replaces: 6..12,
                escaped: true,
            }
        );
        assert_eq!(
            wanted("/add docs/", 10),
            Wanted::Paths {
                partial: "docs/".into(),
                replaces: 5..10,
                escaped: false,
            }
        );
        assert_eq!(wanted("mail me@", 7), Wanted::Nothing);
        assert_eq!(wanted("a slash / in a message", 9), Wanted::Nothing);
    }

    #[test]
    fn a_space_of_several_bytes_ends_a_word_like_any_other() {
        // No-break, narrow no-break and ideographic space: two and three
        // bytes each.
        for space in ['\u{a0}', '\u{202f}', '\u{3000}'] {
            let text = format!("bonjour{space}");
            assert_eq!(wanted(&text, text.len()), Wanted::Nothing, "{space:?}");

            let text = format!("lis{space}@src/ma{space}merci");
            let cursor = text.find("/ma").unwrap() + 3;
            let start = text.find('@').unwrap() + 1;
            assert_eq!(
                wanted(&text, cursor),
                Wanted::Paths {
                    partial: "src/ma".into(),
                    replaces: start..cursor,
                    escaped: true,
                },
                "{space:?}"
            );
        }
    }

    #[test]
    fn a_path_with_a_space_stays_one_word_and_can_be_completed_further() {
        let Some(menu) = paths(vec!["dir with spaces/".to_owned()], 5..6, true) else {
            panic!("no list for the directory");
        };
        assert_eq!(menu.items[0].label, "dir with spaces/");
        assert_eq!(menu.items[0].insert, "dir\\ with\\ spaces/");

        let text = "see @dir\\ with\\ spaces/fi now";
        let cursor = text.find(" now").unwrap();
        assert_eq!(
            wanted(text, cursor),
            Wanted::Paths {
                partial: "dir with spaces/fi".into(),
                replaces: 5..cursor,
                escaped: true,
            }
        );
        // After `/add` the rest of the line is the path as it is.
        let menu = paths(vec!["dir with spaces/".to_owned()], 5..6, false).unwrap();
        assert_eq!(menu.items[0].insert, "dir with spaces/");
    }

    #[test]
    fn a_list_kept_while_the_input_changes_follows_the_word() {
        let listed = vec![
            "src/main.rs".to_owned(),
            "src/map.rs".to_owned(),
            "src/mod.rs".to_owned(),
        ];
        let mut menu = paths(listed, 5..11, true).unwrap();
        menu.select_next();
        assert!(menu.fits("see @src/ma", 11));
        assert!(!menu.fits("see @", 5), "the word got shorter");
        assert!(!menu.fits("see src/ma", 10), "the word is no path any more");

        let narrowed = menu.clone().narrowed("src/ma", 5..11).unwrap();
        assert_eq!(
            narrowed
                .items
                .iter()
                .map(|item| item.label.as_str())
                .collect::<Vec<_>>(),
            ["src/main.rs", "src/map.rs"]
        );
        assert_eq!(
            narrowed.items[narrowed.selected].label, "src/map.rs",
            "the selection stays on its item"
        );

        let shorter = menu.clone().narrowed("", 5..5).unwrap();
        assert_eq!(shorter.items.len(), 3);
        assert_eq!(shorter.replaces, 5..5);
        assert!(shorter.fits("see @", 5));
        assert!(menu.narrowed("src/x", 5..10).is_none());
    }

    #[test]
    fn paths_come_from_the_workspace_and_from_nowhere_else() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), "").unwrap();
        std::fs::write(root.join("src/map.rs"), "").unwrap();
        std::fs::write(root.join("setup.py"), "").unwrap();
        std::fs::write(root.join(".env"), "").unwrap();
        std::fs::write(dir.path().join("secret.txt"), "").unwrap();

        assert_eq!(matching_paths(&root, "s"), ["setup.py", "src/"]);
        assert_eq!(
            matching_paths(&root, "src/ma"),
            ["src/main.rs", "src/map.rs"]
        );
        assert_eq!(matching_paths(&root, ""), ["setup.py", "src/"]);
        assert_eq!(matching_paths(&root, ".e"), [".env"]);
        assert!(matching_paths(&root, "../").is_empty());
        assert!(matching_paths(&root, "missing/").is_empty());
    }

    #[test]
    fn the_selection_wraps_and_stays_on_screen() {
        let Wanted::Menu(mut menu) = wanted("/", 1) else {
            panic!("no list for /");
        };
        menu.select_previous();
        assert_eq!(menu.selected, CATALOG.len() - 1);
        let (shown, selected) = menu.shown(MENU_ROWS);
        assert_eq!(shown.len(), MENU_ROWS);
        assert_eq!(shown[selected].insert, "/quit");
        menu.select_next();
        assert_eq!(menu.shown(MENU_ROWS), (&menu.items[..MENU_ROWS], 0));
    }
}
