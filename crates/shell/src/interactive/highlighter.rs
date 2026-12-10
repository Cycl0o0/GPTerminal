//! Syntax highlighting of the line being typed.

use gpterminal_ui::style::line_editor_style;
use gpterminal_ui::{Role, Theme};
use ratatui::style::{Color, Modifier, Style};
use reedline::{AbbrExpandContext, Highlighter, StyledText};
use tokio::runtime::Handle;

use super::{SharedHook, lock};
use crate::engine::{SharedEngine, TokenKind};

pub(crate) struct LineHighlighter {
    runtime: Handle,
    engine: SharedEngine,
    theme: Theme,
    hook: Option<SharedHook>,
}

impl LineHighlighter {
    pub(crate) fn new(
        runtime: Handle,
        engine: SharedEngine,
        theme: Theme,
        hook: Option<SharedHook>,
    ) -> LineHighlighter {
        LineHighlighter {
            runtime,
            engine,
            theme,
            hook,
        }
    }

    /// The line is the hook's, not shell code.
    fn claimed(&self, line: &str) -> bool {
        self.hook
            .as_ref()
            .is_some_and(|hook| lock(hook).claims(line))
    }
}

impl Highlighter for LineHighlighter {
    fn highlight(&self, line: &str, cursor: usize) -> StyledText {
        let mut styled = StyledText::new();
        if self.claimed(line) {
            let plain = style(TokenKind::Plain, self.theme);
            styled.push((line_editor_style(plain), line.to_owned()));
            return styled;
        }
        let engine = self.runtime.block_on(self.engine.lock());
        for (kind, text) in engine.highlight(line, cursor) {
            styled.push((line_editor_style(style(kind, self.theme)), text));
        }
        styled
    }

    /// The editor asks before it replaces `!!` or `!$` at byte `at`. As in
    /// bash, history is not expanded inside single quotes or after a
    /// backslash; nor in a line that is not shell code.
    fn should_expand_abbr(&self, line: &str, at: usize, _context: AbbrExpandContext) -> bool {
        !self.claimed(line) && !literal_at(line, at)
    }
}

/// Whether the character at byte `at` stands inside single quotes or right
/// after a backslash.
fn literal_at(line: &str, at: usize) -> bool {
    let mut single = false;
    let mut double = false;
    let mut escaped = false;
    for (index, c) in line.char_indices() {
        if index >= at {
            break;
        }
        if single {
            single = c != '\'';
        } else if std::mem::take(&mut escaped) {
        } else {
            match c {
                '\\' => escaped = true,
                '\'' if !double => single = true,
                '"' => double = !double,
                _ => {}
            }
        }
    }
    single || escaped
}

/// A command that exists is bold and one that does not is red; those are
/// roles. Strings, keywords, expansions and options take the palette colours
/// `gpterminal_ui::highlight` gives the same kinds of token in code blocks,
/// so a command looks the same typed here and shown in an answer.
fn style(kind: TokenKind, theme: Theme) -> Style {
    let syntax = |color: Color| {
        if theme.color().has_color() {
            Style::new().fg(color)
        } else {
            Style::new()
        }
    };
    match kind {
        TokenKind::Plain | TokenKind::Operator => theme.style(Role::Body),
        TokenKind::Path => theme.style(Role::Body).add_modifier(Modifier::UNDERLINED),
        TokenKind::Command => theme.style(Role::Command),
        TokenKind::MissingCommand => theme.style(Role::Danger),
        TokenKind::Comment => theme.style(Role::Dim),
        TokenKind::Keyword => syntax(Color::Magenta),
        TokenKind::Quoted => syntax(Color::Green),
        TokenKind::Parameter | TokenKind::Substitution => syntax(Color::Cyan),
        TokenKind::Option => syntax(Color::Yellow),
    }
}

#[cfg(test)]
mod tests {
    use gpterminal_core::settings::ThemeMode;
    use gpterminal_ui::ColorLevel;

    use super::*;

    #[test]
    fn history_is_not_expanded_in_single_quotes_or_after_a_backslash() {
        for (line, literal) in [
            ("echo !!", false),
            ("echo \"keep !!\"", false),
            ("echo 'keep !! literal'", true),
            ("git commit -m 'works!!'", true),
            ("echo \\!!", true),
            ("echo 'a' !!", false),
            ("echo \"it's\" !!", false),
        ] {
            let at = line.find('!').expect("a bang");
            assert_eq!(literal_at(line, at), literal, "{line}");
        }
    }

    #[test]
    fn a_path_is_underlined() {
        let theme = Theme::new(ThemeMode::Auto, ColorLevel::Ansi16);
        let path = style(TokenKind::Path, theme);
        assert!(path.add_modifier.contains(Modifier::UNDERLINED));
        assert_eq!(path.fg, None);
    }

    #[test]
    fn a_missing_command_is_red_and_a_known_one_bold() {
        let theme = Theme::new(ThemeMode::Auto, ColorLevel::Ansi16);
        assert_eq!(style(TokenKind::MissingCommand, theme).fg, Some(Color::Red));
        let command = style(TokenKind::Command, theme);
        assert!(command.add_modifier.contains(Modifier::BOLD));
        assert_eq!(command.fg, None);
        assert_eq!(style(TokenKind::Quoted, theme).fg, Some(Color::Green));
        assert_eq!(style(TokenKind::Plain, theme), Style::new());
    }

    #[test]
    fn without_colour_only_weight_is_left() {
        let theme = Theme::new(ThemeMode::Auto, ColorLevel::None);
        for kind in [
            TokenKind::MissingCommand,
            TokenKind::Keyword,
            TokenKind::Quoted,
            TokenKind::Parameter,
            TokenKind::Substitution,
            TokenKind::Option,
        ] {
            assert_eq!(style(kind, theme).fg, None, "{kind:?}");
        }
        assert!(
            style(TokenKind::Command, theme)
                .add_modifier
                .contains(Modifier::BOLD)
        );
    }
}
