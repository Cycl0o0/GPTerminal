//! The screen on ratatui's test backend, at the sizes the interface is
//! held to: 120 by 36, 80 by 24, 40 by 12, and below the minimum.

use std::path::PathBuf;
use std::time::Instant;

use crossterm::event::KeyCode;
use gpterminal_agent::approval::{ApprovalRequest, CommandRequest};
use gpterminal_agent::events::{ContextFill, Event, Totals, TurnEnd};
use gpterminal_core::settings::ApprovalMode;
use gpterminal_exec::classify;

use super::support::{ctrl, cursor, facts, key, screen, state, type_text};
use crate::conversation::state::{Msg, State};

const SIZES: [(u16, u16); 3] = [(120, 36), (80, 24), (40, 12)];

/// A conversation with a question, a long answer and a tool call.
fn conversation(width: u16, height: u16) -> (State, Instant) {
    let (mut state, now) = state(width, height);
    type_text(&mut state, "refactor the logging module", now);
    state.update(key(KeyCode::Enter), now);
    for row in 0..40 {
        state.update(
            Msg::Agent(Event::Text {
                delta: format!("Paragraph {row} of the answer.\n\n"),
            }),
            now,
        );
    }
    state.update(
        Msg::Agent(Event::ToolStarted {
            id: "a".to_owned(),
            name: "read_file".to_owned(),
            arguments: r#"{"path":"internal/log/log.go"}"#.to_owned(),
        }),
        now,
    );
    (state, now)
}

fn idle(state: &mut State, now: Instant) {
    state.update(
        Msg::Agent(Event::Finished {
            end: TurnEnd::Complete,
        }),
        now,
    );
    state.update(Msg::Idle(state.facts.clone()), now);
}

#[test]
fn the_header_the_input_and_the_footer_are_on_screen_at_every_size() {
    for (width, height) in SIZES {
        let (state, _) = conversation(width, height);
        let rows = screen(&state, width, height);
        let last = usize::from(height) - 1;

        assert!(
            rows[0].starts_with(" gpterminal code"),
            "{width}x{height}: {}",
            rows[0]
        );
        assert_eq!(rows[1].trim().chars().next(), Some('─'), "{width}x{height}");
        assert_eq!(
            rows[last - 1].trim(),
            "❯ Describe a task",
            "{width}x{height}"
        );
        assert!(rows[last - 2].trim().starts_with('─'), "{width}x{height}");
        assert!(rows[last].starts_with(" esc cancel"), "{width}x{height}");
        // The end of the turn so far: the tool line, then what is going on.
        assert!(
            rows[last - 5].contains("read_file"),
            "{width}x{height}: {:?}",
            &rows[last - 6..]
        );
        assert!(
            rows[last - 3].contains("running read_file…"),
            "{width}x{height}"
        );
        for row in &rows {
            assert!(
                row.chars().count() <= usize::from(width),
                "{width}x{height}: {row}"
            );
        }
    }
}

#[test]
fn the_wide_header_names_everything_and_a_narrow_one_keeps_what_matters() {
    let (mut state, now) = state(120, 36);
    let mut facts = facts();
    facts.session = Some("bugfix".to_owned());
    facts.approval = ApprovalMode::Yolo;
    facts.totals = Totals {
        calls: 3,
        cost: 0.084,
        ..Totals::default()
    };
    facts.totals.usage.input = 12_000;
    facts.totals.usage.output = 400;
    state.update(Msg::Facts(facts), now);

    let wide = screen(&state, 120, 36);
    assert_eq!(
        wide[0].split_whitespace().collect::<Vec<_>>().join(" "),
        "gpterminal code · myproject (main) · test-model · effort high · approval yolo · session \
         bugfix 12.4k tok · $0.084"
    );
    assert!(wide[0].ends_with("12.4k tok · $0.084"));
    assert_eq!(wide[0].chars().count(), 119);

    state.update(Msg::Resize(80, 24), now);
    let medium = screen(&state, 80, 24);
    assert_eq!(
        medium[0].split_whitespace().collect::<Vec<_>>().join(" "),
        "gpterminal code · myproject · test-model · approval yolo 12.4k tok · $0.084"
    );

    state.update(Msg::Resize(40, 12), now);
    let narrow = screen(&state, 40, 12);
    assert_eq!(narrow[0].trim(), "gpterminal code · approval yolo");
}

#[test]
fn a_narrow_header_gives_up_the_totals_before_the_project() {
    let (mut state, now) = state(40, 12);
    let mut facts = facts();
    facts.project = Some("work".to_owned());
    facts.branch = None;
    facts.model = "gpt-6.2-sol".to_owned();
    facts.effort = gpterminal_core::settings::Effort::None;
    state.update(Msg::Facts(facts.clone()), now);
    assert_eq!(
        screen(&state, 40, 12)[0],
        " gpterminal code · work · gpt-6.2-sol"
    );

    // The first model call brings totals there is no room for.
    facts.totals = Totals {
        calls: 1,
        cost: 0.01,
        ..Totals::default()
    };
    facts.totals.usage.input = 1_840;
    state.update(Msg::Facts(facts), now);
    assert_eq!(
        screen(&state, 40, 12)[0],
        " gpterminal code · work · gpt-6.2-sol"
    );

    // Where there is room, they are at the right as before.
    state.update(Msg::Resize(60, 12), now);
    assert_eq!(
        screen(&state, 60, 12)[0]
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
        "gpterminal code · work · gpt-6.2-sol 1.8k tok · $0.01"
    );
}

#[test]
fn the_header_shows_the_context_once_it_fills_and_says_when_no_price_is_known() {
    let (mut state, now) = state(120, 36);
    let mut facts = facts();
    facts.totals = Totals {
        calls: 2,
        unpriced_calls: 2,
        ..Totals::default()
    };
    facts.totals.usage.input = 49_000;
    facts.context = ContextFill {
        used: 49_000,
        window: 100_000,
    };
    state.update(Msg::Facts(facts.clone()), now);
    assert!(screen(&state, 120, 36)[0].ends_with("  49.0k tok · unpriced"));

    facts.context.used = 81_000;
    facts.totals.unpriced_calls = 1;
    facts.totals.cost = 0.5;
    state.update(Msg::Facts(facts), now);
    assert!(screen(&state, 120, 36)[0].ends_with("  context 81% · 49.0k tok · $0.50 + unpriced"));
}

#[test]
fn a_screen_below_the_minimum_shows_one_line_saying_so() {
    let (state, _) = conversation(39, 12);
    let rows = screen(&state, 39, 12);
    assert_eq!(rows[0], "terminal too small: 40x10 needed");
    assert!(rows[1..].iter().all(String::is_empty));

    let (state, _) = conversation(80, 9);
    assert_eq!(screen(&state, 80, 9)[0], "terminal too small: 40x10 needed");
}

#[test]
fn the_notice_of_a_screen_too_small_always_names_the_size_that_is_needed() {
    let (state, _) = conversation(30, 8);
    assert_eq!(
        screen(&state, 30, 8)[..3],
        ["terminal too small: 40x10", "needed", ""]
    );

    let (state, _) = conversation(20, 6);
    assert_eq!(
        screen(&state, 20, 6)[..3],
        ["terminal too small:", "40x10 needed", ""]
    );

    // No rows for the sentence: the size alone.
    let (state, _) = conversation(20, 1);
    assert_eq!(screen(&state, 20, 1), ["need 40x10"]);
    let (state, _) = conversation(8, 3);
    assert_eq!(screen(&state, 8, 3)[0], "need 40x");
}

#[test]
fn a_screen_too_small_says_that_a_question_waits_and_shows_nothing_of_it() {
    let (mut state, now) = conversation(80, 24);
    state.update(
        Msg::Asked {
            id: 1,
            request: ApprovalRequest::Command(CommandRequest {
                verdict: classify("touch a.txt"),
                cwd: PathBuf::from("/work/project"),
                outside_paths: Vec::new(),
            }),
        },
        now,
    );
    state.update(Msg::Resize(38, 12), now);

    let rows = screen(&state, 38, 12);

    assert_eq!(
        rows[..3],
        [
            "terminal too small: 40x10 needed; a",
            "question waits, esc declines it",
            ""
        ]
    );
    assert!(!rows.iter().any(|row| row.contains("Run it?")));
}

#[test]
fn the_footer_shows_the_keys_of_the_state_the_screen_is_in() {
    let (mut state, now) = conversation(120, 36);
    idle(&mut state, now);
    assert_eq!(
        screen(&state, 120, 36)[35],
        " enter send · alt+enter newline · / commands · @ files · ctrl+c quit · pgup/pgdn scroll · \
         ctrl+o tool detail"
    );

    type_text(&mut state, "/", now);
    assert_eq!(
        screen(&state, 120, 36)[35],
        " up/down select · tab complete · enter run · esc close"
    );

    state.update(key(KeyCode::Esc), now);
    state.update(key(KeyCode::Backspace), now);
    state.update(ctrl('c'), now);
    assert_eq!(screen(&state, 120, 36)[35], " press ctrl+c again to quit");
}

#[test]
fn the_footer_says_what_enter_does_with_the_selected_item() {
    let (mut state, now) = conversation(120, 36);
    idle(&mut state, now);
    let enter = |state: &State| {
        let footer = screen(state, 120, 36)[35].clone();
        footer
            .split(" · ")
            .find_map(|hint| hint.strip_prefix("enter "))
            .map(str::to_owned)
    };

    // `/add` needs a path still.
    type_text(&mut state, "/ad", now);
    assert_eq!(enter(&state).as_deref(), Some("complete"));

    type_text(&mut state, "d sr", now);
    state.update(
        Msg::Paths {
            partial: "sr".to_owned(),
            matches: vec!["src/".to_owned(), "src.txt".to_owned()],
        },
        now,
    );
    // A directory is gone into; a file ends the line, which Enter sends.
    assert_eq!(enter(&state).as_deref(), Some("complete"));
    state.update(key(KeyCode::Down), now);
    assert_eq!(enter(&state).as_deref(), Some("run"));

    // A path in a message is followed by the rest of the message.
    let (mut state, now) = conversation(120, 36);
    idle(&mut state, now);
    type_text(&mut state, "see @sr", now);
    state.update(
        Msg::Paths {
            partial: "sr".to_owned(),
            matches: vec!["src.txt".to_owned()],
        },
        now,
    );
    assert_eq!(enter(&state).as_deref(), Some("complete"));
}

#[test]
fn the_footer_says_that_the_turn_is_being_cancelled_also_while_reading_further_up() {
    let (mut state, now) = conversation(80, 24);
    state.update(key(KeyCode::PageUp), now);
    assert!(screen(&state, 80, 24)[23].starts_with(" esc cancel"));

    state.update(key(KeyCode::Esc), now);

    let rows = screen(&state, 80, 24);
    assert!(
        !rows
            .iter()
            .any(|row| row.contains("cancelling…") && !row.starts_with(" cancelling")),
        "the line in the transcript is below the view: {rows:#?}"
    );
    assert_eq!(rows[23], " cancelling… · pgup/pgdn scroll");
}

#[test]
fn the_footer_of_a_card_that_was_typed_over_names_the_key_that_turns_to_it() {
    let (mut state, now) = conversation(80, 24);
    state.update(
        Msg::Asked {
            id: 1,
            request: ApprovalRequest::Command(CommandRequest {
                verdict: classify("touch a.txt"),
                cwd: PathBuf::from("/work/project"),
                outside_paths: Vec::new(),
            }),
        },
        now,
    );
    assert_eq!(
        screen(&state, 80, 24)[23],
        " esc decline and stop the turn · pgup/pgdn scroll"
    );

    type_text(&mut state, "ya", now);
    assert_eq!(
        screen(&state, 80, 24)[23],
        " typing ignored: press tab, wait a moment, then answer"
    );
    state.update(Msg::Tick, now + std::time::Duration::from_secs(5));
    assert_eq!(
        screen(&state, 80, 24)[23],
        " tab answer · esc decline and stop the turn · pgup/pgdn scroll"
    );

    state.update(key(KeyCode::Tab), now + std::time::Duration::from_secs(6));
    assert_eq!(
        screen(&state, 80, 24)[23],
        " esc decline and stop the turn · pgup/pgdn scroll"
    );
}

#[test]
fn the_command_list_sits_above_the_input_with_the_selection_marked() {
    let (mut state, now) = state(80, 24);
    type_text(&mut state, "/co", now);
    let rows = screen(&state, 80, 24);
    assert_eq!(
        rows[19],
        "  ❯ /compact  Replace the conversation by a summary to free context"
    );
    assert_eq!(
        rows[20],
        "    /copy     Copy the last answer to the clipboard"
    );
    assert_eq!(rows[22], "  ❯ /co");

    state.update(key(KeyCode::Down), now);
    let rows = screen(&state, 80, 24);
    assert!(rows[19].starts_with("    /compact"));
    assert!(rows[20].starts_with("  ❯ /copy"));
}

#[test]
fn a_card_keeps_its_keys_on_screen_and_the_rule_counts_what_is_below() {
    for (width, height) in SIZES {
        let (mut state, now) = conversation(width, height);
        let line = "tar --create --gzip --file release/artifacts.tar.gz --exclude target --exclude \
                    node_modules --verbose src docs README.md && sha256sum release/artifacts.tar.gz \
                    && gpg --detach-sign release/artifacts.tar.gz && scp release/artifacts.tar.gz \
                    build@example.com:/srv/releases/ && echo uploaded the artifacts to the server";
        state.update(
            Msg::Asked {
                id: 1,
                request: ApprovalRequest::Command(CommandRequest {
                    verdict: classify(line),
                    cwd: PathBuf::from("/work/project"),
                    outside_paths: vec!["/srv/releases/".to_owned()],
                }),
            },
            now,
        );
        let rows = screen(&state, width, height);
        let all = rows.join("\n");
        assert!(all.contains("Run it?"), "{width}x{height}:\n{all}");
        assert!(
            all.contains("[y]") && all.contains("[N]"),
            "{width}x{height}:\n{all}"
        );
        if state.rows_below() > 0 {
            assert!(
                all.contains(&format!("↓ {} more row", state.rows_below())),
                "{width}x{height}:\n{all}"
            );
            assert!(all.contains("$ tar --create"), "{width}x{height}:\n{all}");
        } else {
            assert!(
                all.contains("reaches outside the workspace"),
                "{width}x{height}:\n{all}"
            );
        }
        assert!(
            rows[usize::from(height) - 1].starts_with(" esc decline and stop the turn"),
            "{width}x{height}:\n{all}"
        );
    }
}

#[test]
fn the_rule_says_when_output_arrived_below_the_view() {
    let (mut state, now) = conversation(80, 24);
    state.update(key(KeyCode::PageUp), now);
    assert!(!screen(&state, 80, 24)[21].contains("new output"));

    state.update(
        Msg::Agent(Event::Text {
            delta: "More.\n\n".to_owned(),
        }),
        now,
    );
    assert!(screen(&state, 80, 24)[21].ends_with("↓ new output ──"));

    // The marker stays until the end is on screen again.
    state.update(Msg::Wheel(3), now);
    assert!(screen(&state, 80, 24)[21].ends_with("↓ new output ──"));
    state.update(key(KeyCode::End), now);
    assert!(!screen(&state, 80, 24)[21].contains("new output"));
}

#[test]
fn the_cursor_is_where_the_next_character_goes() {
    let (mut state, now) = state(40, 12);
    assert_eq!(cursor(&state, 40, 12), (4, 10));

    type_text(&mut state, "héllo", now);
    assert_eq!(cursor(&state, 40, 12), (9, 10));

    // A line longer than the box wraps inside it: the box grows by a row
    // and the header stays where it is.
    type_text(&mut state, &" word".repeat(8), now);
    let rows = screen(&state, 40, 12);
    assert!(rows[0].starts_with(" gpterminal code"));
    assert_eq!(rows[9], "  ❯ héllo word word word word word word");
    assert_eq!(rows[10], "     word word");
    assert_eq!(cursor(&state, 40, 12), (14, 10));
}

#[test]
fn the_question_is_the_bottom_edge_of_its_card_and_the_draft_stays_in_the_box() {
    let (mut state, now) = state(80, 24);
    type_text(&mut state, "draft", now);
    state.update(
        Msg::Asked {
            id: 1,
            request: ApprovalRequest::Command(CommandRequest {
                verdict: classify("touch a.txt"),
                cwd: PathBuf::from("/work/project"),
                outside_paths: Vec::new(),
            }),
        },
        now,
    );
    let rows = screen(&state, 80, 24);
    assert_eq!(rows[2], "  $ touch a.txt");
    assert!(rows[4].ends_with("/work/project"), "{}", rows[4]);
    assert!(
        rows[5].starts_with("  Run it?  [y] yes  [N] no"),
        "{}",
        rows[5]
    );
    assert!(rows[6].ends_with("[?] explain"), "{}", rows[6]);
    assert!(rows[7..21].iter().all(String::is_empty));
    assert_eq!(rows[22], "  ❯ draft");
}

#[test]
fn ascii_glyphs_are_used_where_the_terminal_has_no_unicode() {
    use gpterminal_core::settings::ThemeMode;
    use gpterminal_ui::style::{Caps, ColorLevel};

    use crate::conversation::transcript::Paint;

    let now = Instant::now();
    let paint = Paint {
        caps: Caps::new(ColorLevel::None, false, Some(80), true),
        mode: ThemeMode::Auto,
        tool_detail: false,
        thinking: false,
    };
    let mut state = State::new(facts(), paint, Vec::new(), false, now);
    state.update(Msg::Resize(80, 24), now);
    type_text(&mut state, "hello", now);
    state.update(key(KeyCode::Enter), now);

    let rows = screen(&state, 80, 24);
    assert!(rows.iter().all(|row| row.is_ascii()), "{rows:#?}");
    assert_eq!(rows[2], "  > hello");
    assert!(rows[1].trim().starts_with("---"));
}
