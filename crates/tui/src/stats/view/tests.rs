use std::collections::BTreeMap;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use gpterminal_core::settings::ThemeMode;
use gpterminal_core::usage::{Counters, MonthSummary, UsageData};
use gpterminal_ui::style::ColorLevel;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier};

use super::*;

fn counters(count: u64, tokens: (u64, u64), cost: f64, unpriced: u64) -> Counters {
    Counters {
        count,
        input_tokens: tokens.0,
        output_tokens: tokens.1,
        cost,
        unpriced_calls: unpriced,
        ..Counters::default()
    }
}

/// A busy month: every day used, more commands than the table lists, a
/// command and a model without a price, images and audio, two months
/// before it.
fn busy_month() -> UsageData {
    let mut command_usage: BTreeMap<String, Counters> = [
        ("chat", counters(120, (800_000, 300_000), 4.2, 0)),
        ("agent", counters(60, (2_100_000, 90_000), 0.0, 60)),
        (
            "template:explain-the-diff",
            counters(9, (10_000, 5_000), 0.02, 2),
        ),
        ("review", counters(9, (90_000, 10_000), 0.5, 0)),
        ("code", counters(40, (900_000, 120_000), 3.1, 0)),
        ("commit", counters(30, (30_000, 3_000), 0.06, 0)),
        ("fix", counters(12, (12_000, 2_000), 0.03, 0)),
        ("suggest", counters(25, (5_000, 1_000), 0.01, 0)),
        ("imagine", counters(2, (0, 0), 0.084, 0)),
        ("translate", counters(3, (3_000, 3_000), 0.01, 0)),
        ("explain-diff", counters(4, (8_000, 1_000), 0.02, 0)),
        ("read", counters(1, (4_000, 500), 0.01, 0)),
        ("risk", counters(1, (1_000, 100), 0.001, 0)),
    ]
    .into_iter()
    .map(|(name, counters)| (name.to_string(), counters))
    .collect();
    command_usage.insert("s2t".to_string(), counters(1, (0, 0), 0.006, 0));
    UsageData {
        month: "2026-12".to_string(),
        total_cost: 8.054,
        input_tokens: 3_963_000,
        output_tokens: 535_600,
        calls: 317,
        image_cost: 0.084,
        images_generated: 2,
        daily_costs: (1..=31)
            .map(|day| (format!("2026-12-{day:02}"), f64::from(day % 7) * 0.05))
            .collect(),
        command_usage,
        cached_input_tokens: 1_200_000,
        unpriced_calls: 62,
        audio_seconds: 252.0,
        model_usage: [
            (
                "claude-sonnet-5-5",
                counters(180, (2_500_000, 400_000), 7.9, 0),
            ),
            ("llama3.3", counters(60, (2_100_000, 90_000), 0.0, 60)),
            ("gpt-image-1", counters(2, (0, 0), 0.084, 0)),
        ]
        .into_iter()
        .map(|(name, counters)| (name.to_string(), counters))
        .collect(),
        previous_months: vec![
            MonthSummary {
                month: "2026-10".to_string(),
                total_cost: 2.0,
                calls: 50,
                input_tokens: 1_000,
                output_tokens: 500,
            },
            MonthSummary {
                month: "2026-11".to_string(),
                total_cost: 9.5,
                calls: 380,
                input_tokens: 2_000,
                output_tokens: 700,
            },
        ],
        ..UsageData::default()
    }
}

/// $8.054 of $10: past the default warning threshold of 80%.
fn busy() -> Summary {
    Summary::of(&busy_month(), 10.0, 80.0)
}

fn paint() -> Paint {
    Paint {
        theme: Theme::new(ThemeMode::Dark, ColorLevel::Ansi16),
        unicode: true,
    }
}

fn ascii() -> Paint {
    Paint {
        theme: Theme::new(ThemeMode::Dark, ColorLevel::None),
        unicode: false,
    }
}

fn render(summary: &Summary, paint: &Paint, size: (u16, u16), viewport: &mut Viewport) -> Buffer {
    let mut terminal = Terminal::new(TestBackend::new(size.0, size.1)).expect("test terminal");
    terminal
        .draw(|frame| draw(frame, summary, paint, viewport))
        .expect("drawn");
    terminal.backend().buffer().clone()
}

fn drawn(summary: &Summary, paint: &Paint, size: (u16, u16)) -> Vec<String> {
    rows(&render(summary, paint, size, &mut Viewport::default()))
}

/// The screen as text, one string per row, trailing spaces trimmed.
fn rows(buffer: &Buffer) -> Vec<String> {
    let area = buffer.area;
    (0..area.height)
        .map(|y| {
            let row: String = (0..area.width)
                .map(|x| buffer[(x, y)].symbol().to_string())
                .collect();
            row.trim_end().to_string()
        })
        .collect()
}

/// The first cell of `text` on screen.
fn find(buffer: &Buffer, text: &str) -> (u16, u16) {
    let rows = rows(buffer);
    for (y, row) in rows.iter().enumerate() {
        if let Some(byte) = row.find(text) {
            let x = row[..byte].chars().count();
            return (
                u16::try_from(x).expect("on screen"),
                u16::try_from(y).expect("on screen"),
            );
        }
    }
    panic!("{text:?} is not on screen:\n{}", rows.join("\n"));
}

fn row_of(rows: &[String], text: &str) -> usize {
    rows.iter()
        .position(|row| row.contains(text))
        .unwrap_or_else(|| panic!("{text:?} is not on screen:\n{}", rows.join("\n")))
}

fn press(viewport: &mut Viewport, code: KeyCode) {
    viewport.react(&Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
}

#[test]
fn a_busy_month_keeps_its_totals_on_a_24_row_terminal_and_scrolls_the_rest() {
    let summary = busy();
    let mut viewport = Viewport::default();
    let top = rows(&render(&summary, &paint(), (80, 24), &mut viewport));
    assert_eq!(top[0], " gpterminal stats · 2026-12");
    assert_eq!(top[1], format!(" {}", "─".repeat(78)));
    assert_eq!(top[2], "  cost    $8.05 · chat $7.97 · images $0.084");
    assert_eq!(
        top[3],
        "  budget  ███████████████████████████▍──────  80.5% of $10.00  ! near the limit"
    );
    assert_eq!(top[4], "  calls   317 · 62 unpriced");
    assert_eq!(top[5], "  tokens  4.5M · 4.0M in · 536k out · 1.2M cached");
    assert_eq!(top[6], "  media   2 images · 4m 12s of audio");
    assert_eq!(top[7], "");
    assert_eq!(top[8], "  Commands");
    assert_eq!(
        top[23],
        format!(
            " q/esc quit · ↑↓ scroll · pgup/pgdn page · home/end top/bottom{}1–15 of 57",
            " ".repeat(7)
        )
    );

    press(&mut viewport, KeyCode::End);
    let end = rows(&render(&summary, &paint(), (80, 24), &mut viewport));
    // The pinned rows stay; the body shows its last rows.
    assert_eq!(end[..8], top[..8]);
    assert_eq!(end[19], "  Months");
    assert!(end[22].starts_with("  2026-10  ████"), "{}", end[22]);
    assert!(end[23].ends_with(" 43–57 of 57"), "{}", end[23]);
}

#[test]
fn in_one_column_the_commands_come_first_and_the_days_follow_the_models() {
    let summary = busy();
    let mut viewport = Viewport::default();
    let first = rows(&render(&summary, &paint(), (80, 24), &mut viewport));
    assert_eq!(
        first[8..12],
        [
            "  Commands",
            "  command                    calls  tokens  cost",
            "  chat                       120    1.1M    $4.20",
            "  agent                      60     2.2M    unpriced",
        ]
    );
    press(&mut viewport, KeyCode::PageDown);
    let second = rows(&render(&summary, &paint(), (80, 24), &mut viewport));
    let models = row_of(&second, "Models");
    assert_eq!(
        second[models + 2],
        "  claude-sonnet-5-5  180    2.9M    $7.90"
    );
    assert_eq!(second[models + 6], "  Days");
    assert_eq!(
        second[models + 7],
        "  2026-12-01  ████████                                          $0.05"
    );
}

#[test]
fn at_120_columns_the_days_and_the_tables_stand_side_by_side() {
    let screen = drawn(&busy(), &paint(), (120, 36));
    let titles = row_of(&screen, "Days");
    assert_eq!(screen[titles], format!("  Days{}Commands", " ".repeat(53)));
    assert_eq!(
        screen[titles + 2],
        "  2026-12-02  ███████████▍                        $0.10    \
         chat                       120    1.1M    $4.20"
    );
    let months = row_of(&screen, "Months");
    assert!(screen[months + 2].ends_with("2026-11  █████████████████████████  $9.50  380 calls"));
    assert!(screen[35].ends_with(" 1–27 of 32"), "{}", screen[35]);
}

#[test]
fn commands_past_the_top_ten_share_a_row() {
    let summary = busy();
    let lines = ranking("Commands", "command", &summary.commands, &paint(), 76);
    let text: Vec<String> = lines.iter().map(ToString::to_string).collect();
    // Title, header, ten commands and the row of the other four.
    assert_eq!(text.len(), 13, "{text:#?}");
    // imagine, read, risk and s2t.
    assert_eq!(text[12], "4 more                     5      5.6k    $0.101");
    assert_eq!(
        text[9],
        "template:explain-the-diff  9      15.0k   $0.02 + 2 unpriced"
    );
    // Equal counts by name: `review` and the template made 9 calls each.
    assert!(text[8].starts_with("review "), "{}", text[8]);
}

/// Three templates, partly unpriced: the names share their first nine
/// columns and the costs are long.
fn templates() -> Summary {
    let usage = UsageData {
        month: "2026-12".to_string(),
        total_cost: 0.15,
        input_tokens: 120_000,
        output_tokens: 31_500,
        calls: 51,
        unpriced_calls: 6,
        command_usage: ["template:explain", "template:standup", "template:summarize"]
            .into_iter()
            .map(|name| (name.to_string(), counters(17, (40_000, 10_500), 0.05, 2)))
            .collect(),
        ..UsageData::default()
    };
    Summary::of(&usage, 0.0, 80.0)
}

#[test]
fn a_narrow_table_gives_up_detail_before_it_cuts_a_name() {
    let summary = templates();
    let at = |width| -> Vec<String> {
        ranking("Commands", "command", &summary.commands, &paint(), width)
            .iter()
            .map(ToString::to_string)
            .collect()
    };
    assert_eq!(
        at(53)[1..3],
        [
            "command             calls  tokens  cost",
            "template:explain    17     50.5k   $0.05 + 2 unpriced",
        ]
    );
    // The `+` keeps saying that part of the usage has no price.
    assert_eq!(
        at(52)[1..3],
        [
            "command             calls  tokens  cost",
            "template:explain    17     50.5k   $0.05+",
        ]
    );
    // The month's tokens are still in the totals.
    assert_eq!(
        at(40)[1..5],
        [
            "command             calls  cost",
            "template:explain    17     $0.05+",
            "template:standup    17     $0.05+",
            "template:summarize  17     $0.05+",
        ]
    );
    // Narrower still, the names are what is left to shorten.
    assert_eq!(at(28)[4], "template:sum…  17     $0.05+");
}

#[test]
fn at_40_columns_names_with_a_common_prefix_stay_apart() {
    let screen = drawn(&templates(), &paint(), (40, 12));
    assert_eq!(
        screen[6..11],
        [
            "  Commands",
            "  command             calls  cost",
            "  template:explain    17     $0.05+",
            "  template:standup    17     $0.05+",
            "  template:summarize  17     $0.05+",
        ]
    );
}

#[test]
fn the_smallest_layout_holds_at_40_by_10() {
    let summary = busy();
    let screen = drawn(&summary, &paint(), (40, 10));
    assert_eq!(
        screen,
        [
            " gpterminal stats · 2026-12",
            &format!(" {}", "─".repeat(38)),
            "  cost    $8.05 · chat $7.97",
            "  budget  80.5%  ! near the limit",
            "  calls   317 · 62 unpriced",
            "  tokens  4.5M · 4.0M in · 536k out",
            "  media   2 images · 4m 12s of audio",
            "",
            "  Commands",
            &format!(" q/esc quit · ↑↓ scroll{}1–1 of 57", " ".repeat(7)),
        ]
    );
}

#[test]
fn a_terminal_below_40_by_10_gets_a_notice_instead() {
    // The frame is the terminal's real size, which may be narrower than the
    // 20 columns `Term` assumes at the least: the figures stay whole down
    // to 11.
    for size in [(39, 10), (40, 9), (20, 3), (11, 2)] {
        let mut viewport = Viewport::default();
        let screen = rows(&render(&busy(), &paint(), size, &mut viewport));
        assert_eq!(screen[0], " need 40x10", "{size:?}");
        assert_eq!(screen[1], " q quits", "{size:?}");
        assert!(screen[2..].iter().all(String::is_empty), "{size:?}");
        assert!(!viewport.scrolls());
    }
}

#[test]
fn an_empty_month_says_so_and_offers_only_quit() {
    let empty = Summary::of(
        &UsageData {
            month: "2026-12".to_string(),
            ..UsageData::default()
        },
        0.0,
        80.0,
    );
    let screen = drawn(&empty, &paint(), (80, 24));
    assert_eq!(
        screen[..9],
        [
            " gpterminal stats · 2026-12",
            &format!(" {}", "─".repeat(78)),
            "  cost    $0.00",
            "  calls   0",
            "  tokens  0 · 0 in · 0 out",
            "",
            "  · no usage recorded for 2026-12 yet",
            "",
            "",
        ]
    );
    assert_eq!(screen[23], " q/esc quit");
}

#[test]
fn a_new_month_is_compared_with_the_ones_before_it() {
    let usage = UsageData {
        month: "2027-01".to_string(),
        previous_months: busy_month().previous_months,
        ..UsageData::default()
    };
    let screen = drawn(&Summary::of(&usage, 0.0, 80.0), &paint(), (80, 24));
    assert_eq!(
        screen[6..12],
        [
            "  · no usage recorded for 2027-01 yet",
            "",
            "  Months",
            "  2027-01                                              $0.00    0 calls  so far",
            "  2026-11  ██████████████████████████████████████████  $9.50  380 calls",
            "  2026-10  ████████▉                                   $2.00   50 calls",
        ]
    );
}

#[test]
fn the_months_keep_their_columns_whatever_the_amounts() {
    let month = |name: &str, cost: f64, calls: u64| Month {
        month: name.to_string(),
        cost,
        calls,
    };
    let lines: Vec<String> = months(
        &[month("2026-12", 12.5, 1200), month("2026-11", 2.0, 7)],
        &paint(),
        60,
    )
    .iter()
    .map(ToString::to_string)
    .collect();
    assert_eq!(
        lines,
        [
            "Months",
            &format!("2026-12  {}  $12.50  1200 calls  so far", "█".repeat(23)),
            &format!("2026-11  ███▋{}  $2.00      7 calls", " ".repeat(19)),
        ]
    );
}

#[test]
fn the_budget_is_said_in_words_as_well_as_in_colour() {
    let at = |spent: f64| {
        let usage = UsageData {
            month: "2026-12".to_string(),
            total_cost: spent,
            calls: 1,
            ..UsageData::default()
        };
        Summary::of(&usage, 2.0, 80.0)
    };
    let within = render(&at(0.5), &paint(), (80, 24), &mut Viewport::default());
    let row = &rows(&within)[3];
    assert!(row.ends_with("25.0% of $2.00"), "{row}");
    assert!(!row.contains("limit"), "{row}");
    let (x, y) = find(&within, "█");
    assert_eq!(within[(x, y)].fg, Color::Reset);

    let near = render(&at(1.7), &paint(), (80, 24), &mut Viewport::default());
    assert!(rows(&near)[3].ends_with("85.0% of $2.00  ! near the limit"));
    let (x, y) = find(&near, "!");
    assert_eq!(near[(x, y)].fg, Color::Yellow);
    let (x, y) = find(&near, "█");
    assert_eq!(near[(x, y)].fg, Color::Yellow);

    let reached = render(&at(2.0), &paint(), (80, 24), &mut Viewport::default());
    assert!(rows(&reached)[3].ends_with("100.0% of $2.00  ✗ limit reached"));
    let (x, y) = find(&reached, "✗");
    assert_eq!(reached[(x, y)].fg, Color::Red);

    // No limit, no row.
    let unlimited = drawn(&Summary::of(&busy_month(), 0.0, 80.0), &paint(), (80, 24));
    assert!(unlimited[3].starts_with("  calls"), "{}", unlimited[3]);
}

#[test]
fn the_gauge_fills_in_proportion_and_its_track_shows_the_rest() {
    let line = gauge(25.0, 20, Style::new(), &paint());
    assert_eq!(
        line.to_string(),
        format!("{}{}", "█".repeat(5), "─".repeat(15))
    );
    let over = gauge(150.0, 10, Style::new(), &paint());
    assert_eq!(over.to_string(), "█".repeat(10));
    let ascii = gauge(50.0, 10, Style::new(), &ascii());
    assert_eq!(ascii.to_string(), "#####-----");
}

#[test]
fn labels_take_the_theme_roles_rather_than_fixed_colours() {
    let light = Paint {
        theme: Theme::new(ThemeMode::Light, ColorLevel::Ansi256),
        unicode: true,
    };
    let on_light = render(&busy(), &light, (120, 36), &mut Viewport::default());
    let (x, y) = find(&on_light, "cost");
    // Faint text washes out on a light background.
    assert!(on_light[(x, y)].modifier.contains(Modifier::ITALIC));
    assert!(!on_light[(x, y)].modifier.contains(Modifier::DIM));
    let on_dark = render(&busy(), &paint(), (120, 36), &mut Viewport::default());
    let (x, y) = find(&on_dark, "cost");
    assert!(on_dark[(x, y)].modifier.contains(Modifier::DIM));

    for buffer in [&on_light, &on_dark] {
        for cell in buffer.content() {
            assert!(
                !matches!(
                    cell.fg,
                    Color::White | Color::Gray | Color::Rgb(..) | Color::Indexed(_)
                ),
                "{cell:?}"
            );
            assert_eq!(cell.bg, Color::Reset, "{cell:?}");
        }
    }

    let monochrome = render(&busy(), &ascii(), (120, 36), &mut Viewport::default());
    assert!(
        monochrome
            .content()
            .iter()
            .all(|cell| cell.fg == Color::Reset && cell.bg == Color::Reset)
    );
}

#[test]
fn an_ascii_terminal_gets_ascii_rules_bars_and_hints() {
    let screen = drawn(&busy(), &ascii(), (80, 24));
    for row in &screen {
        assert!(row.is_ascii(), "{row}");
    }
    assert!(screen[1].starts_with(" ------"), "{}", screen[1]);
    assert!(screen[3].contains("#####-----"), "{}", screen[3]);
    assert!(screen[3].ends_with("! near the limit"), "{}", screen[3]);
    assert!(screen[0].contains(" - 2026-12"), "{}", screen[0]);
    assert!(
        screen[23].starts_with(" q/esc quit - up/down scroll"),
        "{}",
        screen[23]
    );
    assert!(screen[23].ends_with(" 1-15 of 57"), "{}", screen[23]);
}

#[test]
fn a_name_with_control_characters_cannot_reach_the_terminal_as_one() {
    let mut usage = busy_month();
    usage.month = "2026-12\u{1b}[2J".to_string();
    usage.command_usage.insert(
        "template:\u{1b}]0;owned\u{7}\u{202e}".to_string(),
        counters(500, (1, 1), 0.0, 0),
    );
    usage
        .daily_costs
        .insert("2026-12-32\u{1b}[31m".to_string(), 0.5);
    let buffer = render(
        &Summary::of(&usage, 0.0, 80.0),
        &paint(),
        (200, 60),
        &mut Viewport::default(),
    );
    for cell in buffer.content() {
        assert!(
            !cell
                .symbol()
                .chars()
                .any(|c| c.is_control() || c == '\u{202e}'),
            "{cell:?}"
        );
    }
    let screen = rows(&buffer);
    assert!(screen[0].contains("2026-12\\u{1b}[2J"), "{}", screen[0]);
    assert!(
        screen
            .iter()
            .any(|row| row.contains("template:\\u{1b}]0;owned")),
        "{screen:#?}"
    );
}

#[test]
fn bars_scale_to_the_largest_value_and_never_hide_a_small_one() {
    assert_eq!(bar(1.0, 1.0, 10, true), "█".repeat(10));
    assert_eq!(bar(0.5, 1.0, 3, true), "█▌");
    assert_eq!(bar(0.0001, 1.0, 10, true), "▏");
    assert_eq!(bar(0.0001, 1.0, 10, false), "#");
    assert_eq!(bar(0.0, 1.0, 10, true), "");
    assert_eq!(bar(-3.0, 1.0, 10, true), "");
    assert_eq!(bar(5.0, 0.0, 10, true), "");

    let days = vec![
        Day {
            date: "2026-12-01".to_string(),
            cost: 0.5,
        },
        Day {
            date: "2026-12-02".to_string(),
            cost: 2.0,
        },
    ];
    let chart: Vec<String> = daily(&days, &paint(), 40)
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        chart,
        [
            "Days",
            "2026-12-01  █████▎                 $0.50",
            "2026-12-02  █████████████████████  $2.00",
        ]
    );
    // Too narrow for bars: the amounts stay.
    let narrow: Vec<String> = daily(&days, &paint(), 22)
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(narrow[1], "2026-12-01  $0.50");
}

#[test]
fn audio_time_reads_as_seconds_minutes_or_hours() {
    assert_eq!(seconds(0.4), "0.4s");
    assert_eq!(seconds(42.0), "42s");
    assert_eq!(seconds(252.0), "4m 12s");
    assert_eq!(seconds(7_500.0), "2h 05m");
    assert_eq!(seconds(-5.0), "0.0s");
}

#[test]
fn detail_is_dropped_from_the_right_before_anything_is_cut() {
    let paint = paint();
    let first = vec![Span::raw("4.5M")];
    let more = [vec![Span::raw("4.0M in")], vec![Span::raw("536k out")]];
    let at = |width| with_details(first.clone(), &more, width, &paint).to_string();
    assert_eq!(at(40), "4.5M · 4.0M in · 536k out");
    assert_eq!(at(24), "4.5M · 4.0M in");
    assert_eq!(at(13), "4.5M");
    assert_eq!(at(3), "4.…");
}
