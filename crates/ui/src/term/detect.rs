//! Working out what a stream can show from the environment and from what
//! the operating system says about it.

use gpterminal_core::Env;
use gpterminal_core::settings::ThemeMode;

use crate::style::{Caps, ColorLevel};

/// The `--color` option.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ColorChoice {
    /// Colour on a terminal, none on a pipe, unless the environment says
    /// otherwise.
    #[default]
    Auto,
    Always,
    Never,
}

impl ColorChoice {
    pub const ALL: [ColorChoice; 3] = [ColorChoice::Auto, ColorChoice::Always, ColorChoice::Never];

    pub fn as_str(self) -> &'static str {
        match self {
            ColorChoice::Auto => "auto",
            ColorChoice::Always => "always",
            ColorChoice::Never => "never",
        }
    }

    /// Exact, lower-case match.
    pub fn parse(name: &str) -> Option<ColorChoice> {
        ColorChoice::ALL
            .into_iter()
            .find(|choice| choice.as_str() == name)
    }
}

/// What the operating system says about one stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Probe {
    /// The stream is a terminal that understands escape sequences.
    pub terminal: bool,
    /// The columns the terminal reported.
    pub columns: Option<u16>,
}

/// `windows` is a parameter so the Windows Terminal rules are tested on
/// every platform.
pub(crate) fn caps(env: &dyn Env, choice: ColorChoice, probe: Probe, windows: bool) -> Caps {
    // A dumb terminal shows escape sequences as text, so it is treated as a
    // stream that cannot take any.
    let tty = probe.terminal && env.get("TERM").as_deref() != Some("dumb");
    let colored = match choice {
        ColorChoice::Never => false,
        ColorChoice::Always => true,
        // NO_COLOR wins over CLICOLOR_FORCE: the first is a statement about
        // the user, the second about one pipeline.
        ColorChoice::Auto if env.get("NO_COLOR").is_some() => false,
        ColorChoice::Auto if env.get("CLICOLOR_FORCE").is_some_and(|value| value != "0") => true,
        ColorChoice::Auto => tty,
    };
    let color = if colored {
        depth(env, windows)
    } else {
        ColorLevel::None
    };
    let columns = probe
        .columns
        .or_else(|| env.get("COLUMNS")?.trim().parse().ok());
    Caps::new(color, unicode(env, windows), columns, tty)
}

fn in_windows_terminal(env: &dyn Env, windows: bool) -> bool {
    windows && env.get("WT_SESSION").is_some()
}

fn depth(env: &dyn Env, windows: bool) -> ColorLevel {
    let colorterm = env
        .get("COLORTERM")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let term = env.get("TERM").unwrap_or_default().to_ascii_lowercase();
    if colorterm == "truecolor"
        || colorterm == "24bit"
        || term.ends_with("-direct")
        || in_windows_terminal(env, windows)
    {
        ColorLevel::TrueColor
    } else if term.contains("256color") {
        ColorLevel::Ansi256
    } else {
        ColorLevel::Ansi16
    }
}

fn unicode(env: &dyn Env, windows: bool) -> bool {
    // The first of these that is set decides, as in the C library.
    let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
        .into_iter()
        .find_map(|name| env.get(name))
        .unwrap_or_default()
        .to_ascii_lowercase();
    locale.contains("utf-8") || locale.contains("utf8") || in_windows_terminal(env, windows)
}

/// `auto` becomes `light` when the terminal says its background is light.
/// `COLORFGBG` (`fg;bg`, set by rxvt, Konsole, iTerm2 and others) is the only
/// signal that costs nothing to read; without it `auto` stays as it is, and
/// the palette colours chosen for it are readable on both backgrounds.
pub(crate) fn theme_mode(env: &dyn Env, configured: ThemeMode) -> ThemeMode {
    if configured != ThemeMode::Auto {
        return configured;
    }
    let background = env
        .get("COLORFGBG")
        .and_then(|value| value.rsplit(';').next()?.trim().parse::<u8>().ok());
    match background {
        Some(0..=6 | 8) | None => ThemeMode::Auto,
        Some(_) => ThemeMode::Light,
    }
}
