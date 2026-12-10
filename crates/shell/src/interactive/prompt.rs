//! The prompt: the user's own `PS1` when their startup files set one,
//! otherwise one line that says where the shell is and how the last command
//! went.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gpterminal_ui::ansi::line_to_ansi;
use gpterminal_ui::{Caps, Role, Theme, units};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use reedline::{Prompt, PromptEditMode, PromptHistorySearch, PromptHistorySearchStatus};

use super::Ran;
use crate::engine::UserPrompt;

/// A command that took at least this long has its duration shown.
const SLOW: Duration = Duration::from_secs(2);

/// What the default prompt shows.
pub(crate) struct View<'a> {
    pub working_dir: &'a Path,
    pub home: Option<&'a Path>,
    /// The line that ran since the last prompt, if one did.
    pub last: Option<&'a Ran>,
    /// A word for the right side, set through `Session::set_note`.
    pub note: Option<&'a str>,
}

/// What the line editor draws, already styled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LinePrompt {
    left: String,
    right: String,
    continuation: String,
}

impl LinePrompt {
    pub(crate) fn default_for(view: &View<'_>, theme: Theme, caps: &Caps) -> LinePrompt {
        let glyphs = caps.glyphs();
        let failed = view.last.is_some_and(|ran| ran.status != 0);
        let accent = theme.style(Role::Accent);

        let mut left = vec![Span::styled(
            abbreviate_home(view.working_dir, view.home),
            accent.add_modifier(Modifier::BOLD),
        )];
        if let Some(branch) = git_branch(view.working_dir) {
            left.push(Span::raw(" "));
            left.push(Span::styled(branch, theme.style(Role::Dim)));
        }
        left.push(Span::raw(" "));
        left.push(Span::styled(
            glyphs.prompt,
            if failed {
                theme.style(Role::Danger)
            } else {
                accent
            },
        ));
        left.push(Span::raw(" "));

        let mut right = Vec::new();
        if let Some(ran) = view.last {
            if ran.duration >= SLOW {
                right.push(units::duration(ran.duration));
            }
            if ran.status != 0 {
                right.push(format!("{} {}", glyphs.failure, ran.status));
            }
        }
        right.extend(view.note.map(str::to_owned));

        LinePrompt {
            left: line_to_ansi(&Line::from(left), caps),
            right: dim(&right.join("  "), theme, caps),
            continuation: default_continuation(theme, caps),
        }
    }

    /// The prompt the user's `PS1` expands to. It carries its own colours.
    pub(crate) fn from_user(
        prompt: UserPrompt,
        note: Option<&str>,
        theme: Theme,
        caps: &Caps,
    ) -> LinePrompt {
        let right = match note {
            Some(note) if prompt.right.is_empty() => dim(note, theme, caps),
            Some(note) => format!("{} {}", prompt.right, dim(note, theme, caps)),
            None => prompt.right,
        };
        LinePrompt {
            left: prompt.left,
            right,
            continuation: prompt.continuation,
        }
    }
}

fn dim(text: &str, theme: Theme, caps: &Caps) -> String {
    if text.is_empty() {
        return String::new();
    }
    line_to_ansi(&Line::styled(text.to_owned(), theme.style(Role::Dim)), caps)
}

fn default_continuation(theme: Theme, caps: &Caps) -> String {
    dim(&format!("{} ", caps.glyphs().ellipsis), theme, caps)
}

impl Prompt for LinePrompt {
    fn render_prompt_left(&self) -> Cow<'_, str> {
        // The editor miscounts the rows of a prompt that begins with a line
        // break (reedline issue 707); a leading space avoids it.
        if self.left.starts_with('\n') {
            Cow::Owned(format!(" {}", self.left))
        } else {
            Cow::Borrowed(&self.left)
        }
    }

    fn render_prompt_right(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.right)
    }

    fn render_prompt_indicator(&self, _mode: PromptEditMode) -> Cow<'_, str> {
        Cow::Borrowed("")
    }

    fn render_prompt_multiline_indicator(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.continuation)
    }

    fn render_prompt_history_search_indicator(&self, search: PromptHistorySearch) -> Cow<'_, str> {
        Cow::Owned(match search.status {
            PromptHistorySearchStatus::Passing => format!("(history search: {}) ", search.term),
            PromptHistorySearchStatus::Failing => format!("(no match: {}) ", search.term),
        })
    }

    // The strings above are styled already; the editor must not colour them
    // again.
    fn get_prompt_color(&self) -> reedline::Color {
        reedline::Color::Default
    }

    fn get_prompt_multiline_color(&self) -> reedline::Color {
        reedline::Color::Default
    }

    fn get_indicator_color(&self) -> reedline::Color {
        reedline::Color::Default
    }

    fn get_prompt_right_color(&self) -> reedline::Color {
        reedline::Color::Default
    }
}

/// `dir` with the home directory written as `~`. Whole path components are
/// compared: `/home/bobby` is not inside `/home/bob`.
pub(crate) fn abbreviate_home(dir: &Path, home: Option<&Path>) -> String {
    let Some(rest) = home
        .filter(|home| !home.as_os_str().is_empty())
        .and_then(|home| dir.strip_prefix(home).ok())
    else {
        return dir.display().to_string();
    };
    if rest.as_os_str().is_empty() {
        String::from("~")
    } else {
        Path::new("~").join(rest).display().to_string()
    }
}

/// The branch checked out in the repository `dir` is in, read from the
/// repository's `HEAD` file: no process is started for a prompt. A detached
/// head is shown as the start of its commit id.
pub(crate) fn git_branch(dir: &Path) -> Option<String> {
    let git_dir = dir.ancestors().find_map(|ancestor| {
        let entry = ancestor.join(".git");
        if entry.is_dir() {
            return Some(entry);
        }
        // A worktree or a submodule has a file that points at its directory.
        let pointer = std::fs::read_to_string(&entry).ok()?;
        let target = PathBuf::from(pointer.strip_prefix("gitdir:")?.trim());
        Some(if target.is_absolute() {
            target
        } else {
            ancestor.join(target)
        })
    })?;
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.trim();
    match head.strip_prefix("ref:") {
        Some(reference) => {
            let reference = reference.trim();
            let branch = reference.strip_prefix("refs/heads/").unwrap_or(reference);
            (!branch.is_empty()).then(|| branch.to_owned())
        }
        None => {
            let id: String = head.chars().take(7).collect();
            (id.len() == 7 && id.chars().all(|c| c.is_ascii_hexdigit())).then_some(id)
        }
    }
}

#[cfg(test)]
mod tests {
    use gpterminal_core::settings::ThemeMode;
    use gpterminal_ui::ColorLevel;

    use super::*;

    fn plain() -> (Theme, Caps) {
        let caps = Caps::new(ColorLevel::None, true, Some(80), true);
        (caps.theme(ThemeMode::Auto), caps)
    }

    fn ran(status: u8, millis: u64) -> Ran {
        Ran {
            line: String::from("make"),
            status,
            duration: Duration::from_millis(millis),
        }
    }

    fn view<'a>(dir: &'a Path, home: Option<&'a Path>, last: Option<&'a Ran>) -> View<'a> {
        View {
            working_dir: dir,
            home,
            last,
            note: None,
        }
    }

    /// Text without the escape sequences that style it.
    fn text(styled: &str) -> String {
        let mut out = String::new();
        let mut chars = styled.chars();
        while let Some(c) = chars.next() {
            if c == '\u{1b}' {
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    #[test]
    fn home_is_abbreviated_by_whole_components() {
        let home = Path::new("/home/bob");
        assert_eq!(abbreviate_home(Path::new("/home/bob"), Some(home)), "~");
        assert_eq!(
            abbreviate_home(Path::new("/home/bob/src/app"), Some(home)),
            Path::new("~").join("src/app").display().to_string()
        );
        assert_eq!(
            abbreviate_home(Path::new("/home/bobby/src"), Some(home)),
            "/home/bobby/src"
        );
        assert_eq!(abbreviate_home(Path::new("/etc"), Some(home)), "/etc");
        assert_eq!(abbreviate_home(Path::new("/etc"), None), "/etc");
        assert_eq!(
            abbreviate_home(Path::new("/etc"), Some(Path::new(""))),
            "/etc"
        );
    }

    #[test]
    fn the_default_prompt_is_the_directory_and_the_glyph() {
        let (theme, caps) = plain();
        let dir = tempfile::tempdir().expect("temp dir");
        let prompt = LinePrompt::default_for(&view(dir.path(), None, None), theme, &caps);
        assert_eq!(
            text(&prompt.left),
            format!("{} \u{276f} ", dir.path().display())
        );
        assert_eq!(prompt.right, "");
        assert_eq!(text(&prompt.continuation), "\u{2026} ");
    }

    #[test]
    fn the_branch_of_a_repository_is_shown_from_any_depth() {
        let (theme, caps) = plain();
        let repo = tempfile::tempdir().expect("temp dir");
        std::fs::create_dir_all(repo.path().join(".git")).expect("create");
        std::fs::write(repo.path().join(".git/HEAD"), "ref: refs/heads/feature/x\n")
            .expect("write");
        let deep = repo.path().join("a/b");
        std::fs::create_dir_all(&deep).expect("create");

        assert_eq!(git_branch(&deep).as_deref(), Some("feature/x"));
        let prompt = LinePrompt::default_for(&view(&deep, Some(repo.path()), None), theme, &caps);
        assert_eq!(
            text(&prompt.left),
            format!(
                "{} feature/x \u{276f} ",
                Path::new("~").join("a/b").display()
            )
        );
    }

    #[test]
    fn a_detached_head_and_a_worktree_pointer_are_read() {
        let repo = tempfile::tempdir().expect("temp dir");
        std::fs::create_dir_all(repo.path().join(".git/worktrees/wt")).expect("create");
        std::fs::write(
            repo.path().join(".git/HEAD"),
            "3f2a9c1d4b5e6f708192a3b4c5d6e7f8091a2b3c\n",
        )
        .expect("write");
        assert_eq!(git_branch(repo.path()).as_deref(), Some("3f2a9c1"));

        std::fs::write(
            repo.path().join(".git/worktrees/wt/HEAD"),
            "ref: refs/heads/side\n",
        )
        .expect("write");
        let worktree = tempfile::tempdir().expect("temp dir");
        std::fs::write(
            worktree.path().join(".git"),
            format!(
                "gitdir: {}\n",
                repo.path().join(".git/worktrees/wt").display()
            ),
        )
        .expect("write");
        assert_eq!(git_branch(worktree.path()).as_deref(), Some("side"));
    }

    #[test]
    fn no_branch_outside_a_repository_or_with_an_unreadable_head() {
        let dir = tempfile::tempdir().expect("temp dir");
        assert_eq!(git_branch(dir.path()), None);
        std::fs::create_dir_all(dir.path().join(".git")).expect("create");
        std::fs::write(dir.path().join(".git/HEAD"), "garbage\n").expect("write");
        assert_eq!(git_branch(dir.path()), None);
    }

    #[test]
    fn a_failure_and_a_slow_command_show_on_the_right() {
        let (theme, caps) = plain();
        let dir = tempfile::tempdir().expect("temp dir");

        let quick_ok = ran(0, 150);
        let prompt =
            LinePrompt::default_for(&view(dir.path(), None, Some(&quick_ok)), theme, &caps);
        assert_eq!(prompt.right, "");

        let slow_ok = ran(0, 2400);
        let prompt = LinePrompt::default_for(&view(dir.path(), None, Some(&slow_ok)), theme, &caps);
        assert_eq!(text(&prompt.right), "2.4s");

        let slow_failure = ran(2, 65_000);
        let mut failed = view(dir.path(), None, Some(&slow_failure));
        failed.note = Some("fix");
        let prompt = LinePrompt::default_for(&failed, theme, &caps);
        assert_eq!(text(&prompt.right), "1m 05s  \u{2717} 2  fix");
    }

    #[test]
    fn the_glyph_turns_red_after_a_failure_and_ascii_terminals_get_ascii() {
        let caps = Caps::new(ColorLevel::Ansi16, false, Some(80), true);
        let theme = caps.theme(ThemeMode::Auto);
        let dir = tempfile::tempdir().expect("temp dir");

        let ok = LinePrompt::default_for(&view(dir.path(), None, None), theme, &caps);
        assert!(text(&ok.left).ends_with(" > "));
        assert!(!ok.left.contains("\u{1b}[31m"), "{:?}", ok.left);

        let failure = ran(1, 10);
        let failed = LinePrompt::default_for(&view(dir.path(), None, Some(&failure)), theme, &caps);
        assert!(failed.left.contains("31"), "{:?}", failed.left);
        assert_eq!(text(&failed.right), "x 1");
    }

    #[test]
    fn a_user_prompt_is_passed_through_with_its_own_continuation() {
        let (theme, caps) = plain();
        let user = UserPrompt {
            left: String::from("\nme@host $ "),
            right: String::new(),
            continuation: String::from("> "),
        };
        let prompt = LinePrompt::from_user(user, Some("fix"), theme, &caps);
        assert_eq!(prompt.render_prompt_left(), " \nme@host $ ");
        assert_eq!(text(&prompt.right), "fix");
        assert_eq!(prompt.render_prompt_multiline_indicator(), "> ");
    }

    #[test]
    fn roles_keep_their_colour_and_weight_in_the_editor() {
        let caps = Caps::new(ColorLevel::Ansi16, true, Some(80), true);
        let theme = caps.theme(ThemeMode::Auto);
        let danger = gpterminal_ui::style::line_editor_style(theme.style(Role::Danger));
        assert_eq!(danger.foreground, Some(nu_ansi_term::Color::Red));
        let command = gpterminal_ui::style::line_editor_style(theme.style(Role::Command));
        assert!(command.is_bold);
        assert_eq!(command.foreground, None);
        assert!(gpterminal_ui::style::line_editor_style(theme.style(Role::Dim)).is_dimmed);
    }
}
