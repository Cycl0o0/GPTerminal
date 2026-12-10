//! The visual vocabulary: what a terminal can show, the roles text can
//! play, and the glyphs that mark status.
//!
//! Colours come from the terminal's own 16-colour palette, never from fixed
//! RGB values, so output follows the user's theme on light and dark
//! backgrounds alike. No role is told apart by colour alone: wherever a
//! colour carries meaning a glyph and a word carry it too, and with colour
//! off the theme still returns the bold, dim and underline that structure
//! the text.

use std::time::Duration;

use gpterminal_core::settings::ThemeMode;
use ratatui::style::{Color, Modifier, Style};

#[cfg(test)]
mod tests;

/// How much colour an output stream takes, least to most.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ColorLevel {
    None,
    Ansi16,
    Ansi256,
    TrueColor,
}

impl ColorLevel {
    pub fn has_color(self) -> bool {
        self != ColorLevel::None
    }
}

/// What a piece of text is, which decides how it looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    /// Content: the answer, the output.
    Body,
    Strong,
    /// Metadata, hints, timestamps, rules.
    Dim,
    /// What the user acts on: the prompt glyph, the selected item.
    Accent,
    /// A shell command shown to the user.
    Command,
    /// A file path. A path that is the subject of the line is `Strong`.
    Path,
    Success,
    Caution,
    Danger,
    /// A key name in a key hint.
    Key,
    /// A heading. A top-level heading is this patched with `Accent`.
    Heading,
    /// An inline code span.
    Code,
    Link,
}

impl Role {
    pub const ALL: [Role; 13] = [
        Role::Body,
        Role::Strong,
        Role::Dim,
        Role::Accent,
        Role::Command,
        Role::Path,
        Role::Success,
        Role::Caution,
        Role::Danger,
        Role::Key,
        Role::Heading,
        Role::Code,
        Role::Link,
    ];
}

/// Maps roles to styles for one output stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    mode: ThemeMode,
    color: ColorLevel,
}

impl Theme {
    pub fn new(mode: ThemeMode, color: ColorLevel) -> Theme {
        Theme { mode, color }
    }

    /// How much colour the stream this theme is for takes. A renderer that
    /// colours by something other than a role (syntax highlighting) goes by
    /// it.
    pub fn color(&self) -> ColorLevel {
        self.color
    }

    pub fn style(&self, role: Role) -> Style {
        let plain = Style::new();
        let style = match role {
            Role::Body | Role::Path => plain,
            Role::Strong | Role::Command | Role::Key | Role::Heading => {
                plain.add_modifier(Modifier::BOLD)
            }
            // Faint text washes out on a light background; italic keeps
            // metadata apart from content there without losing contrast.
            Role::Dim if self.mode == ThemeMode::Light => plain.add_modifier(Modifier::ITALIC),
            Role::Dim => plain.add_modifier(Modifier::DIM),
            Role::Accent => plain.fg(Color::Cyan),
            Role::Success => plain.fg(Color::Green),
            Role::Caution => plain.fg(Color::Yellow),
            Role::Danger => plain.fg(Color::Red),
            Role::Code => plain.fg(Color::Magenta),
            Role::Link => plain.add_modifier(Modifier::UNDERLINED),
        };
        if self.color.has_color() {
            style
        } else {
            Style { fg: None, ..style }
        }
    }
}

/// The status and structure marks, in the set the terminal can show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Glyphs {
    pub success: &'static str,
    pub failure: &'static str,
    pub caution: &'static str,
    pub info: &'static str,
    /// Before the input the user is typing.
    pub prompt: &'static str,
    /// Before a user turn in a transcript.
    pub user: &'static str,
    /// Before a tool call in a transcript.
    pub tool: &'static str,
    pub bullet: &'static str,
    pub ellipsis: &'static str,
    pub vertical_rule: &'static str,
    pub horizontal_rule: &'static str,
    /// The sign of lines removed: `+3 −2`.
    pub minus: &'static str,
    /// The spinner's frames, one per [`Glyphs::SPINNER_INTERVAL`].
    pub spinner: &'static [&'static str],
}

impl Glyphs {
    pub const SPINNER_INTERVAL: Duration = Duration::from_millis(80);

    pub const UNICODE: Glyphs = Glyphs {
        success: "✓",
        failure: "✗",
        caution: "!",
        info: "·",
        prompt: "❯",
        user: "›",
        tool: "⏵",
        bullet: "•",
        ellipsis: "…",
        vertical_rule: "│",
        horizontal_rule: "─",
        minus: "\u{2212}",
        spinner: &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"],
    };

    pub const ASCII: Glyphs = Glyphs {
        success: "ok",
        failure: "x",
        caution: "!",
        info: "-",
        prompt: ">",
        user: ">",
        tool: ">",
        bullet: "*",
        ellipsis: "...",
        vertical_rule: "|",
        horizontal_rule: "-",
        minus: "-",
        spinner: &["-", "\\", "|", "/"],
    };

    pub fn for_unicode(unicode: bool) -> &'static Glyphs {
        if unicode {
            &Glyphs::UNICODE
        } else {
            &Glyphs::ASCII
        }
    }
}

/// What one output stream can show. stdout and stderr each have their own:
/// one may be a terminal while the other is a pipe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caps {
    pub color: ColorLevel,
    /// The stream takes the Unicode glyph set.
    pub unicode: bool,
    /// Columns available, within [`Caps::MIN_WIDTH`]..=[`Caps::MAX_WIDTH`].
    pub width: u16,
    /// The stream is a terminal: spinners and cursor movement are allowed.
    pub tty: bool,
}

impl Caps {
    pub const MIN_WIDTH: u16 = 20;
    pub const MAX_WIDTH: u16 = 400;
    /// The width assumed when the terminal does not report one.
    pub const DEFAULT_WIDTH: u16 = 80;
    /// Prose is not wrapped wider than this, however wide the terminal is:
    /// long lines are hard to read.
    pub const MAX_PROSE_WIDTH: u16 = 100;

    /// `columns` is what the terminal reported, if it reported anything.
    pub fn new(color: ColorLevel, unicode: bool, columns: Option<u16>, tty: bool) -> Caps {
        let width = columns
            .unwrap_or(Caps::DEFAULT_WIDTH)
            .clamp(Caps::MIN_WIDTH, Caps::MAX_WIDTH);
        Caps {
            color,
            unicode,
            width,
            tty,
        }
    }

    pub fn glyphs(&self) -> &'static Glyphs {
        Glyphs::for_unicode(self.unicode)
    }

    /// The width paragraphs wrap at.
    pub fn prose_width(&self) -> u16 {
        self.width.min(Caps::MAX_PROSE_WIDTH)
    }

    pub fn theme(&self, mode: ThemeMode) -> Theme {
        Theme::new(mode, self.color)
    }
}

/// What a style looks like in a line editor built on reedline, which takes
/// a style type of its own.
pub fn line_editor_style(style: Style) -> nu_ansi_term::Style {
    use nu_ansi_term::Color as Nu;

    let mut converted = nu_ansi_term::Style::new();
    converted.foreground = style.fg.and_then(|color| {
        Some(match color {
            Color::Reset => return None,
            Color::Black => Nu::Black,
            Color::Red => Nu::Red,
            Color::Green => Nu::Green,
            Color::Yellow => Nu::Yellow,
            Color::Blue => Nu::Blue,
            Color::Magenta => Nu::Magenta,
            Color::Cyan => Nu::Cyan,
            Color::Gray => Nu::White,
            Color::DarkGray => Nu::DarkGray,
            Color::LightRed => Nu::LightRed,
            Color::LightGreen => Nu::LightGreen,
            Color::LightYellow => Nu::LightYellow,
            Color::LightBlue => Nu::LightBlue,
            Color::LightMagenta => Nu::LightMagenta,
            Color::LightCyan => Nu::LightCyan,
            Color::White => Nu::LightGray,
            Color::Indexed(index) => Nu::Fixed(index),
            Color::Rgb(r, g, b) => Nu::Rgb(r, g, b),
        })
    });
    let has = |modifier| style.add_modifier.contains(modifier);
    converted.is_bold = has(Modifier::BOLD);
    converted.is_dimmed = has(Modifier::DIM);
    converted.is_italic = has(Modifier::ITALIC);
    converted.is_underline = has(Modifier::UNDERLINED);
    converted.is_reverse = has(Modifier::REVERSED);
    converted
}
