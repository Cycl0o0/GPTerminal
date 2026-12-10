use unicode_width::UnicodeWidthStr;

use super::*;

const MODES: [ThemeMode; 3] = [ThemeMode::Auto, ThemeMode::Dark, ThemeMode::Light];
const LEVELS: [ColorLevel; 4] = [
    ColorLevel::None,
    ColorLevel::Ansi16,
    ColorLevel::Ansi256,
    ColorLevel::TrueColor,
];

fn bold() -> Style {
    Style::new().add_modifier(Modifier::BOLD)
}

#[test]
fn each_role_has_the_style_of_the_design_language() {
    let theme = Theme::new(ThemeMode::Dark, ColorLevel::Ansi16);
    let expected = [
        (Role::Body, Style::new()),
        (Role::Strong, bold()),
        (Role::Dim, Style::new().add_modifier(Modifier::DIM)),
        (Role::Accent, Style::new().fg(Color::Cyan)),
        (Role::Command, bold()),
        (Role::Path, Style::new()),
        (Role::Success, Style::new().fg(Color::Green)),
        (Role::Caution, Style::new().fg(Color::Yellow)),
        (Role::Danger, Style::new().fg(Color::Red)),
        (Role::Key, bold()),
        (Role::Heading, bold()),
        (Role::Code, Style::new().fg(Color::Magenta)),
        (Role::Link, Style::new().add_modifier(Modifier::UNDERLINED)),
    ];
    assert_eq!(expected.map(|(role, _)| role), Role::ALL);
    for (role, style) in expected {
        assert_eq!(theme.style(role), style, "{role:?}");
    }
}

#[test]
fn a_top_level_heading_is_bold_and_accented() {
    let theme = Theme::new(ThemeMode::Auto, ColorLevel::Ansi16);
    assert_eq!(
        theme.style(Role::Heading).patch(theme.style(Role::Accent)),
        Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)
    );
}

#[test]
fn a_theme_says_how_much_colour_its_stream_takes() {
    let piped = Caps::new(ColorLevel::None, true, None, false);
    assert_eq!(piped.theme(ThemeMode::Auto).color(), ColorLevel::None);
    let terminal = Caps::new(ColorLevel::Ansi256, true, Some(100), true);
    assert_eq!(terminal.theme(ThemeMode::Dark).color(), ColorLevel::Ansi256);
}

#[test]
fn the_theme_mode_changes_only_dim_text() {
    let dark = Theme::new(ThemeMode::Dark, ColorLevel::Ansi16);
    let auto = Theme::new(ThemeMode::Auto, ColorLevel::Ansi16);
    let light = Theme::new(ThemeMode::Light, ColorLevel::Ansi16);

    assert_eq!(
        light.style(Role::Dim),
        Style::new().add_modifier(Modifier::ITALIC)
    );
    for role in Role::ALL {
        assert_eq!(auto.style(role), dark.style(role), "{role:?}");
        if role != Role::Dim {
            assert_eq!(light.style(role), dark.style(role), "{role:?}");
        }
    }
}

#[test]
fn without_colour_the_structure_stays() {
    for mode in MODES {
        let plain = Theme::new(mode, ColorLevel::None);
        let coloured = Theme::new(mode, ColorLevel::Ansi16);
        for role in Role::ALL {
            let style = plain.style(role);
            assert_eq!(style.fg, None, "{role:?}");
            // Bold, dim, italic and underline are not colour and survive.
            assert_eq!(
                style.add_modifier,
                coloured.style(role).add_modifier,
                "{role:?}"
            );
        }
        assert_eq!(plain.style(Role::Strong), bold());
        assert_eq!(plain.style(Role::Danger), Style::new());
    }
}

#[test]
fn only_the_terminal_palette_is_used_and_never_a_background() {
    let palette = [
        Color::Black,
        Color::Red,
        Color::Green,
        Color::Yellow,
        Color::Blue,
        Color::Magenta,
        Color::Cyan,
        Color::Gray,
        Color::DarkGray,
        Color::LightRed,
        Color::LightGreen,
        Color::LightYellow,
        Color::LightBlue,
        Color::LightMagenta,
        Color::LightCyan,
        Color::White,
    ];
    for mode in MODES {
        for level in LEVELS {
            for role in Role::ALL {
                let style = Theme::new(mode, level).style(role);
                assert_eq!(style.bg, None, "{mode:?} {level:?} {role:?}");
                if let Some(color) = style.fg {
                    assert!(palette.contains(&color), "{role:?} uses {color:?}");
                }
            }
        }
    }
}

#[test]
fn richer_colour_levels_do_not_change_the_roles() {
    for mode in MODES {
        for role in Role::ALL {
            let base = Theme::new(mode, ColorLevel::Ansi16).style(role);
            assert_eq!(Theme::new(mode, ColorLevel::Ansi256).style(role), base);
            assert_eq!(Theme::new(mode, ColorLevel::TrueColor).style(role), base);
        }
    }
}

#[test]
fn colour_levels_are_ordered() {
    assert!(ColorLevel::None < ColorLevel::Ansi16);
    assert!(ColorLevel::Ansi16 < ColorLevel::Ansi256);
    assert!(ColorLevel::Ansi256 < ColorLevel::TrueColor);
    assert!(!ColorLevel::None.has_color());
    assert!(LEVELS[1..].iter().all(|level| level.has_color()));
}

fn status_glyphs(glyphs: &Glyphs) -> [&'static str; 11] {
    [
        glyphs.success,
        glyphs.failure,
        glyphs.caution,
        glyphs.info,
        glyphs.prompt,
        glyphs.user,
        glyphs.tool,
        glyphs.bullet,
        glyphs.ellipsis,
        glyphs.vertical_rule,
        glyphs.horizontal_rule,
    ]
}

#[test]
fn the_glyph_sets_are_the_ones_of_the_design_language() {
    assert_eq!(
        status_glyphs(&Glyphs::UNICODE),
        ["✓", "✗", "!", "·", "❯", "›", "⏵", "•", "…", "│", "─"]
    );
    assert_eq!(
        status_glyphs(&Glyphs::ASCII),
        ["ok", "x", "!", "-", ">", ">", ">", "*", "...", "|", "-"]
    );
    assert_eq!(Glyphs::ASCII.spinner, ["-", "\\", "|", "/"]);
    assert_eq!(Glyphs::UNICODE.spinner.len(), 10);
    assert_eq!(Glyphs::SPINNER_INTERVAL, Duration::from_millis(80));
}

#[test]
fn the_ascii_set_is_ascii_and_unicode_glyphs_take_one_column() {
    for glyph in status_glyphs(&Glyphs::ASCII)
        .iter()
        .chain(Glyphs::ASCII.spinner)
    {
        assert!(glyph.is_ascii(), "{glyph}");
    }
    // Layout code counts on one column per glyph; a spinner frame of
    // another width would make the label jump.
    for glyph in status_glyphs(&Glyphs::UNICODE)
        .iter()
        .chain(Glyphs::UNICODE.spinner)
    {
        assert_eq!(glyph.width(), 1, "{glyph}");
    }
    for frame in Glyphs::ASCII.spinner {
        assert_eq!(frame.width(), 1, "{frame}");
    }
}

#[test]
fn the_glyph_set_follows_the_terminal() {
    assert_eq!(Glyphs::for_unicode(true), &Glyphs::UNICODE);
    assert_eq!(Glyphs::for_unicode(false), &Glyphs::ASCII);

    let utf8 = Caps::new(ColorLevel::Ansi16, true, Some(120), true);
    let ascii = Caps::new(ColorLevel::None, false, None, false);
    assert_eq!(utf8.glyphs().success, "✓");
    assert_eq!(ascii.glyphs().success, "ok");
}

#[test]
fn the_width_is_clamped_and_defaults_to_80_columns() {
    let width = |columns| Caps::new(ColorLevel::None, false, columns, false).width;
    assert_eq!(width(None), 80);
    assert_eq!(width(Some(0)), 20);
    assert_eq!(width(Some(19)), 20);
    assert_eq!(width(Some(20)), 20);
    assert_eq!(width(Some(132)), 132);
    assert_eq!(width(Some(400)), 400);
    assert_eq!(width(Some(u16::MAX)), 400);
}

#[test]
fn prose_wraps_at_the_terminal_width_up_to_100_columns() {
    let prose = |columns| Caps::new(ColorLevel::None, false, columns, false).prose_width();
    assert_eq!(prose(Some(40)), 40);
    assert_eq!(prose(None), 80);
    assert_eq!(prose(Some(100)), 100);
    assert_eq!(prose(Some(240)), 100);
}

#[test]
fn a_stream_gets_the_theme_for_its_own_colour_level() {
    let piped = Caps::new(ColorLevel::None, true, None, false);
    let terminal = Caps::new(ColorLevel::TrueColor, true, Some(100), true);
    assert_eq!(
        piped.theme(ThemeMode::Auto).style(Role::Accent),
        Style::new()
    );
    assert_eq!(
        terminal.theme(ThemeMode::Auto).style(Role::Accent),
        Style::new().fg(Color::Cyan)
    );
}
