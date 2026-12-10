//! Styled text to the bytes a terminal understands.
//!
//! This is the only place that writes SGR sequences. It decides two things
//! per stream: whether escape sequences may be written at all (a terminal,
//! or colour forced on a pipe) and how much colour the stream takes. A style
//! richer than the stream is reduced, never dropped: an RGB colour becomes
//! the nearest palette entry.
//!
//! It is also where untrusted text is made safe to show. File contents,
//! command lines proposed by a model and server replies all end up in spans;
//! a raw escape character in one of them could move the cursor, rewrite the
//! command shown above an approval prompt or reorder what the user reads.
//! Every such character is written as a visible escape instead.

use std::borrow::Cow;
use std::fmt::Write as _;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Text};

use crate::style::{Caps, ColorLevel};

#[cfg(test)]
mod tests;

const MODIFIER_CODES: [(Modifier, u8); 9] = [
    (Modifier::BOLD, 1),
    (Modifier::DIM, 2),
    (Modifier::ITALIC, 3),
    (Modifier::UNDERLINED, 4),
    (Modifier::SLOW_BLINK, 5),
    (Modifier::RAPID_BLINK, 6),
    (Modifier::REVERSED, 7),
    (Modifier::HIDDEN, 8),
    (Modifier::CROSSED_OUT, 9),
];

const RESET: &str = "\x1b[0m";

/// The xterm defaults for the 16 palette colours. A terminal theme may
/// repaint them; they are only used to find the nearest entry for a colour
/// the stream cannot show.
const PALETTE_RGB: [(u8, u8, u8); 16] = [
    (0, 0, 0),
    (205, 0, 0),
    (0, 205, 0),
    (205, 205, 0),
    (0, 0, 238),
    (205, 0, 205),
    (0, 205, 205),
    (229, 229, 229),
    (127, 127, 127),
    (255, 0, 0),
    (0, 255, 0),
    (255, 255, 0),
    (92, 92, 255),
    (255, 0, 255),
    (0, 255, 255),
    (255, 255, 255),
];

const CUBE_STEPS: [u8; 6] = [0, 95, 135, 175, 215, 255];

/// Control characters would drive the terminal, and so would the line and
/// paragraph separators where a terminal honours them; the explicit
/// bidirectional embeddings, overrides and isolates would show text in an
/// order other than the one it has.
fn is_hazard(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{2028}' | '\u{2029}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        )
}

/// `text` with each character `escaped` picks written as its escape.
fn escape(text: &str, escaped: impl Fn(char) -> bool) -> Cow<'_, str> {
    if !text.chars().any(&escaped) {
        return Cow::Borrowed(text);
    }
    let mut written = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        if escaped(c) {
            written.extend(c.escape_default());
        } else {
            written.push(c);
        }
    }
    Cow::Owned(written)
}

/// `text` with every control and bidirectional-override character replaced
/// by a visible escape such as `\u{1b}` or `\t`, so that what is measured
/// and laid out is exactly what will be shown.
pub fn visible(text: &str) -> Cow<'_, str> {
    escape(text, is_hazard)
}

/// Like [`visible`], but a tab stays a tab: the terminal knows where its tab
/// stops are, and text copied back out of it should still hold one.
pub(crate) fn printable(text: &str) -> Cow<'_, str> {
    escape(text, |c| is_hazard(c) && c != '\t')
}

/// Whether [`visible`] would change `text`.
pub(crate) fn has_hazard(text: &str) -> bool {
    text.chars().any(is_hazard)
}

/// Like [`visible`], with every backslash doubled as well. What `visible`
/// writes for a tab, `\t`, is also what a typed backslash and `t` look
/// like; here the second comes out as `\\t`, so two different texts never
/// read the same.
pub(crate) fn unambiguous(text: &str) -> Cow<'_, str> {
    escape(text, |c| is_hazard(c) || c == '\\')
}

fn palette_index(color: Color) -> Option<u8> {
    Some(match color {
        Color::Black => 0,
        Color::Red => 1,
        Color::Green => 2,
        Color::Yellow => 3,
        Color::Blue => 4,
        Color::Magenta => 5,
        Color::Cyan => 6,
        Color::Gray => 7,
        Color::DarkGray => 8,
        Color::LightRed => 9,
        Color::LightGreen => 10,
        Color::LightYellow => 11,
        Color::LightBlue => 12,
        Color::LightMagenta => 13,
        Color::LightCyan => 14,
        Color::White => 15,
        Color::Indexed(index) if index < 16 => index,
        _ => return None,
    })
}

fn indexed_rgb(index: u8) -> (u8, u8, u8) {
    match index {
        0..=15 => PALETTE_RGB[usize::from(index)],
        16..=231 => {
            let cube = usize::from(index - 16);
            (
                CUBE_STEPS[cube / 36],
                CUBE_STEPS[cube / 6 % 6],
                CUBE_STEPS[cube % 6],
            )
        }
        _ => {
            let grey = 8 + 10 * (index - 232);
            (grey, grey, grey)
        }
    }
}

fn distance(a: (u8, u8, u8), b: (u8, u8, u8)) -> u32 {
    let square = |x: u8, y: u8| u32::from(x.abs_diff(y)).pow(2);
    square(a.0, b.0) + square(a.1, b.1) + square(a.2, b.2)
}

fn nearest_palette(rgb: (u8, u8, u8)) -> u8 {
    (0u8..16)
        .min_by_key(|&index| distance(PALETTE_RGB[usize::from(index)], rgb))
        .unwrap_or(7)
}

fn nearest_indexed(rgb: (u8, u8, u8)) -> u8 {
    let step = |value: u8| {
        (0u8..6)
            .min_by_key(|&i| CUBE_STEPS[usize::from(i)].abs_diff(value))
            .unwrap_or(0)
    };
    let (r, g, b) = (step(rgb.0), step(rgb.1), step(rgb.2));
    let cube = 16 + 36 * r + 6 * g + b;
    let average = (u16::from(rgb.0) + u16::from(rgb.1) + u16::from(rgb.2)) / 3;
    let ramp = u8::try_from(average.saturating_sub(8) / 10)
        .unwrap_or(23)
        .min(23);
    let grey = 232 + ramp;
    if distance(indexed_rgb(grey), rgb) < distance(indexed_rgb(cube), rgb) {
        grey
    } else {
        cube
    }
}

/// Appends the SGR parameters selecting `color`, reduced to what `level`
/// can show. `base` is 30 for a foreground and 40 for a background.
fn push_color(codes: &mut String, color: Color, base: u8, level: ColorLevel) {
    let mut push = |code: std::fmt::Arguments<'_>| {
        if !codes.is_empty() {
            codes.push(';');
        }
        // Writing into a String cannot fail.
        let _ = codes.write_fmt(code);
    };
    let palette = |index: u8| {
        if index < 8 {
            base + index
        } else {
            base + 60 + (index - 8)
        }
    };
    if color == Color::Reset {
        push(format_args!("{}", base + 9));
    } else if let Some(index) = palette_index(color) {
        push(format_args!("{}", palette(index)));
    } else {
        let (rgb, index) = match color {
            Color::Rgb(r, g, b) => ((r, g, b), None),
            Color::Indexed(index) => (indexed_rgb(index), Some(index)),
            _ => return,
        };
        match (level, index) {
            (ColorLevel::TrueColor, None) => {
                push(format_args!("{};2;{};{};{}", base + 8, rgb.0, rgb.1, rgb.2));
            }
            (ColorLevel::TrueColor | ColorLevel::Ansi256, Some(index)) => {
                push(format_args!("{};5;{index}", base + 8));
            }
            (ColorLevel::Ansi256, None) => {
                push(format_args!("{};5;{}", base + 8, nearest_indexed(rgb)));
            }
            _ => push(format_args!("{}", palette(nearest_palette(rgb)))),
        }
    }
}

/// The SGR parameters for `style` on a stream with `caps`; empty when the
/// style shows as plain text there.
fn sgr_codes(style: Style, caps: &Caps) -> String {
    let mut codes = String::new();
    // A pipe gets no escape sequences at all unless colour was forced on it.
    if !caps.tty && !caps.color.has_color() {
        return codes;
    }
    for (modifier, code) in MODIFIER_CODES {
        if style.add_modifier.contains(modifier) {
            if !codes.is_empty() {
                codes.push(';');
            }
            let _ = write!(codes, "{code}");
        }
    }
    if caps.color.has_color() {
        if let Some(fg) = style.fg {
            push_color(&mut codes, fg, 30, caps.color);
        }
        if let Some(bg) = style.bg {
            push_color(&mut codes, bg, 40, caps.color);
        }
    }
    codes
}

fn push_line(out: &mut String, line: &Line<'_>, base: Style, caps: &Caps) {
    let base = base.patch(line.style);
    let mut open = String::new();
    for span in &line.spans {
        if span.content.is_empty() {
            continue;
        }
        let codes = sgr_codes(base.patch(span.style), caps);
        if codes != open {
            if !open.is_empty() {
                out.push_str(RESET);
            }
            if !codes.is_empty() {
                let _ = write!(out, "\x1b[{codes}m");
            }
            open = codes;
        }
        out.push_str(&printable(&span.content));
    }
    if !open.is_empty() {
        out.push_str(RESET);
    }
}

/// One line as it is written to a stream with `caps`, without a line ending.
///
/// Alignment is a layout concern and is not applied: inline output starts at
/// the left edge.
pub fn line_to_ansi(line: &Line<'_>, caps: &Caps) -> String {
    let mut out = String::new();
    push_line(&mut out, line, Style::new(), caps);
    out
}

/// Each line of `text` as it is written to a stream with `caps`, without
/// line endings.
pub fn text_to_ansi(text: &Text<'_>, caps: &Caps) -> Vec<String> {
    text.lines
        .iter()
        .map(|line| {
            let mut out = String::new();
            push_line(&mut out, line, text.style, caps);
            out
        })
        .collect()
}
