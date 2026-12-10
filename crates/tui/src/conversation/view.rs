//! The screen, drawn from the state: a header, the transcript, the open
//! card's keys, the list above the input, the input box and the footer.
//!
//! Every height comes from [`State::geometry`], which the state uses for
//! scrolling too, so what is drawn and what is scrolled cannot disagree.

use gpterminal_core::settings::{ApprovalMode, Effort};
use gpterminal_ui::components::{KeyHints, Look};
use gpterminal_ui::layout::{self, Breaks};
use gpterminal_ui::style::Role;
use ratatui::Frame;
use ratatui::layout::Position;
use ratatui::text::{Line, Span};

use super::QUIT_PATIENCE;
use super::card::Asked;
use super::state::{Facts, MIN_HEIGHT, MIN_WIDTH, State};
use super::transcript::MARGIN;
use gpterminal_ui::units;

/// Columns the prompt glyph and its spaces take before the input.
const INPUT_LEAD: usize = MARGIN + 2;

/// The fill of the context window, in percent, from which the header shows
/// it.
const CONTEXT_SHOWN_FROM: u8 = 50;

pub(crate) fn draw(frame: &mut Frame<'_>, state: &State) {
    let area = frame.area();
    let width = usize::from(area.width);
    let paint = state.transcript.paint();
    let look = Look::sized(
        paint.caps.theme(paint.mode),
        paint.caps.glyphs(),
        width.saturating_sub(2).max(1),
    );
    let Some(geometry) = state.geometry() else {
        for (row, line) in too_small(state, width, usize::from(area.height))
            .iter()
            .enumerate()
        {
            put(frame, row, line);
        }
        return;
    };

    put(frame, 0, &header(&state.facts, &look, width));
    put(frame, 1, &rule(&look, width, None));

    let body = state.body_rows();
    for (index, line) in body.iter().enumerate() {
        put(frame, 2 + index, line);
    }

    // The question is the card's bottom edge: directly under what it asks
    // about, also when that does not fill the screen.
    for (index, line) in state.prompt_rows().iter().enumerate() {
        put(frame, 2 + body.len() + index, line);
    }
    let mut row = 2 + geometry.transcript + geometry.prompt;

    if let Some(menu) = &state.menu {
        let (items, selected) = menu.shown(geometry.menu);
        let label_width = items
            .iter()
            .map(|item| layout::width(&item.label))
            .max()
            .unwrap_or(0);
        for (index, item) in items.iter().enumerate() {
            let chosen = index == selected;
            let mark = if chosen { look.glyphs.prompt } else { " " };
            let label_role = if chosen { Role::Accent } else { Role::Body };
            let line = Line::from(vec![
                Span::raw(" ".repeat(MARGIN)),
                Span::styled(mark, look.style(Role::Accent)),
                Span::raw(" "),
                Span::styled(
                    format!("{:<label_width$}", item.label),
                    look.style(label_role),
                ),
                Span::raw("  "),
                Span::styled(item.detail.clone(), look.style(Role::Dim)),
            ]);
            put(
                frame,
                row,
                &layout::truncate(&line, width.saturating_sub(1), look.glyphs.ellipsis),
            );
            row += 1;
        }
    }

    let marker = marker(state, paint.caps.unicode);
    put(frame, row, &rule(&look, width, marker.as_deref()));
    row += 1;

    let input_top = row;
    let shown = state.editor.shown(geometry.input);
    if state.editor.is_empty() {
        let placeholder = match state.facts.mode {
            "code" => "Describe a task",
            _ => "Ask anything",
        };
        put(
            frame,
            row,
            &Line::from(vec![
                Span::raw(" ".repeat(MARGIN)),
                Span::styled(look.glyphs.prompt, look.style(Role::Accent)),
                Span::raw(" "),
                Span::styled(placeholder, look.style(Role::Dim)),
            ]),
        );
    } else {
        for (index, text) in shown.rows.iter().enumerate() {
            let lead = if index == 0 {
                vec![
                    Span::raw(" ".repeat(MARGIN)),
                    Span::styled(look.glyphs.prompt, look.style(Role::Accent)),
                    Span::raw(" "),
                ]
            } else {
                vec![Span::raw(" ".repeat(INPUT_LEAD))]
            };
            let mut line = Line::from(lead);
            line.spans.push(Span::raw(text.clone()));
            put(frame, row + index, &line);
        }
    }
    // A card takes the keys; the cursor shows where typing goes only while
    // typing goes somewhere.
    if state.card().is_none() {
        let (cursor_row, cursor_column) = shown.cursor;
        let x = (INPUT_LEAD + cursor_column).min(width.saturating_sub(1));
        frame.set_cursor_position(Position::new(
            u16::try_from(x).unwrap_or(u16::MAX),
            u16::try_from(input_top + cursor_row).unwrap_or(u16::MAX),
        ));
    }

    put(frame, input_top + geometry.input, &footer(state, &look));
}

/// All a screen below the minimum size shows: the size that is needed, on
/// as many rows as the sentence takes, and that a question waits when one
/// does. Where not even that fits, the size alone.
fn too_small(state: &State, width: usize, height: usize) -> Vec<Line<'static>> {
    let mut notice = format!("terminal too small: {MIN_WIDTH}x{MIN_HEIGHT} needed");
    if state.card().is_some() {
        notice.push_str("; a question waits, esc declines it");
    }
    let rows = layout::wrap_line(&Line::from(notice), width.max(1), 0, Breaks::Words);
    if rows.len() <= height {
        return rows;
    }
    let size = Line::from(format!("need {MIN_WIDTH}x{MIN_HEIGHT}"));
    vec![layout::truncate(&size, width, "")]
}

fn put(frame: &mut Frame<'_>, row: usize, line: &Line<'_>) {
    let area = frame.area();
    let Ok(row) = u16::try_from(row) else {
        return;
    };
    if row < area.height {
        frame
            .buffer_mut()
            .set_line(area.x, area.y + row, line, area.width);
    }
}

/// A dim rule across the screen. `marker` is written into its right end.
fn rule(look: &Look, width: usize, marker: Option<&str>) -> Line<'static> {
    let dim = look.style(Role::Dim);
    let dash = look.glyphs.horizontal_rule;
    let room = width.saturating_sub(2);
    let Some(marker) = marker.filter(|marker| layout::width(marker) + 6 <= room) else {
        return Line::from(vec![Span::raw(" "), Span::styled(dash.repeat(room), dim)]);
    };
    let before = room - layout::width(marker) - 4;
    Line::from(vec![
        Span::raw(" "),
        Span::styled(format!("{} ", dash.repeat(before)), dim),
        Span::styled(marker.to_owned(), dim),
        Span::styled(format!(" {}", dash.repeat(2)), dim),
    ])
}

/// What the rule above the input says about rows below the screen: that
/// output arrived there while the user was reading further up, or how far
/// down the end is.
fn marker(state: &State, unicode: bool) -> Option<String> {
    let below = state.rows_below();
    if below == 0 {
        return None;
    }
    let arrow = if unicode { "↓" } else { "v" };
    Some(if state.has_unseen() {
        format!("{arrow} new output")
    } else {
        format!("{arrow} {}", units::counted(below, "more row", "more rows"))
    })
}

/// One dim line: what kind of conversation this is and what it runs on,
/// with the session's totals at the right. On a narrow screen fields give
/// way in a fixed order; an approval mode that is not the default one is
/// the last to go, because it says what will run unasked.
fn header(facts: &Facts, look: &Look, width: usize) -> Line<'static> {
    let dim = look.style(Role::Dim);
    let mut session = facts.session.clone();
    let mut effort = (facts.effort != Effort::None).then(|| facts.effort.as_str());
    let mut branch = facts.branch.clone();
    let mut project = facts.project.clone();
    let mut totals = totals(facts, look);
    let mut model = Some(facts.model.clone());
    let room = width.saturating_sub(2);
    let mut step = 0;
    loop {
        let mut fields = vec![Span::styled(format!("gpterminal {}", facts.mode), dim)];
        if let Some(project) = &project {
            fields.push(Span::styled(
                match &branch {
                    Some(branch) => format!("{project} ({branch})"),
                    None => project.clone(),
                },
                dim,
            ));
        }
        if let Some(model) = &model {
            fields.push(Span::styled(model.clone(), dim));
        }
        if let Some(effort) = effort {
            fields.push(Span::styled(format!("effort {effort}"), dim));
        }
        if facts.approval != ApprovalMode::Default {
            fields.push(Span::styled(
                format!("approval {}", facts.approval.as_str()),
                look.style(Role::Caution),
            ));
        }
        if let Some(session) = &session {
            fields.push(Span::styled(format!("session {session}"), dim));
        }
        let mut left = Line::default();
        for field in fields {
            if !left.spans.is_empty() {
                left.spans
                    .push(Span::styled(format!(" {} ", look.glyphs.info), dim));
            }
            left.spans.push(field);
        }
        let left_width = layout::line_width(&left);
        let right_width = totals
            .as_deref()
            .map_or(0, |totals| layout::width(totals) + 2);
        if left_width + right_width <= room {
            let mut line = Line::from(vec![Span::raw(" ")]);
            line.spans.extend(layout::clean(&left).spans);
            if let Some(totals) = totals {
                line.spans.push(Span::raw(
                    " ".repeat(room - left_width - layout::width(&totals)),
                ));
                line.spans.push(Span::styled(totals, dim));
            }
            return line;
        }
        match step {
            0 => session = None,
            1 => effort = None,
            2 => branch = None,
            // The totals are the rightmost field and `/tokens` has them;
            // they go before a name of what the conversation works on.
            3 => totals = None,
            4 => project = None,
            5 => model = None,
            _ => {
                let mut line = Line::from(vec![Span::raw(" ")]);
                line.spans
                    .extend(layout::truncate(&left, room, look.glyphs.ellipsis).spans);
                return line;
            }
        }
        step += 1;
    }
}

/// What the session has used so far, and how full the context window is
/// once that is worth knowing: from [`CONTEXT_SHOWN_FROM`] percent on, as
/// the conversation nears the point where it gets compacted.
fn totals(facts: &Facts, look: &Look) -> Option<String> {
    let totals = &facts.totals;
    if totals.calls == 0 {
        return None;
    }
    let cost = if totals.unpriced_calls == totals.calls {
        "unpriced".to_owned()
    } else if totals.unpriced_calls > 0 {
        format!("{} + unpriced", units::cost(totals.cost))
    } else {
        units::cost(totals.cost)
    };
    let separator = look.glyphs.info;
    let used = format!(
        "{} tok {separator} {cost}",
        units::tokens(totals.usage.total())
    );
    let filled = facts.context.percent();
    Some(if filled >= CONTEXT_SHOWN_FROM {
        format!("context {filled}% {separator} {used}")
    } else {
        used
    })
}

/// The keys for the state the screen is in, or the line that answers the
/// last key.
fn footer(state: &State, look: &Look) -> Line<'static> {
    let mut line = Line::from(vec![Span::raw(" ")]);
    if let Some(flash) = &state.flash {
        let text = layout::one_line(Span::styled(flash.text.clone(), look.style(Role::Body)));
        line.spans
            .extend(layout::truncate(&text, look.width(), look.glyphs.ellipsis).spans);
        return line;
    }
    let dim = look.style(Role::Dim);
    if state.is_leaving() {
        let text = Line::from(Span::styled(
            format!(
                "leaving: waiting up to {} for the turn to stop",
                units::clock(QUIT_PATIENCE)
            ),
            dim,
        ));
        line.spans
            .extend(layout::truncate(&text, look.width(), look.glyphs.ellipsis).spans);
        return line;
    }
    let cancelling = state.busy.as_ref().is_some_and(|busy| busy.cancelling);
    let hints: Vec<(&str, &str)> = if let Some(card) = state.card() {
        match card.asked {
            Asked::Tool(_) if card.is_typed_over() => vec![
                ("tab", "answer"),
                ("esc", "decline and stop the turn"),
                ("pgup/pgdn", "scroll"),
            ],
            Asked::Tool(_) => vec![
                ("esc", "decline and stop the turn"),
                ("pgup/pgdn", "scroll"),
            ],
            Asked::NewConversation { .. } => vec![("y", "start anew"), ("n", "stay")],
        }
    } else if let Some(menu) = &state.menu {
        // Enter on an item that leaves nothing to type sends the line: a
        // command without an argument, a value, a file given to `/add`.
        let runs = menu.items.get(menu.selected).is_some_and(|item| item.runs);
        let enter = if runs { "run" } else { "complete" };
        vec![
            ("up/down", "select"),
            ("tab", "complete"),
            ("enter", enter),
            ("esc", "close"),
        ]
    } else if cancelling {
        // Said here as well as in the transcript's last row, which is out
        // of view while the user reads further up.
        line.spans.push(Span::styled(
            format!("cancelling{}", look.glyphs.ellipsis),
            dim,
        ));
        line.spans
            .push(Span::styled(format!(" {} ", look.glyphs.info), dim));
        vec![("pgup/pgdn", "scroll")]
    } else if state.busy.is_some() {
        vec![
            ("esc", "cancel"),
            ("pgup/pgdn", "scroll"),
            ("ctrl+o", "tool detail"),
            ("ctrl+t", "thinking"),
        ]
    } else {
        vec![
            ("enter", "send"),
            ("alt+enter", "newline"),
            ("/", "commands"),
            ("@", "files"),
            ("ctrl+c", "quit"),
            ("pgup/pgdn", "scroll"),
            ("ctrl+o", "tool detail"),
            ("ctrl+t", "thinking"),
            ("ctrl+s", "save"),
            ("ctrl+n", "new"),
        ]
    };
    line.spans.extend(KeyHints::new(hints).line(look).spans);
    line
}
