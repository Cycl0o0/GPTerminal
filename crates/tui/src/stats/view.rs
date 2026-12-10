//! The dashboard drawn into a frame.
//!
//! The header, the month's totals and the key hints stay where they are;
//! the days, the commands, the models and the earlier months below the
//! totals scroll. Wide enough, the days take the left column and the tables
//! the right one.
//!
//! Colours are the theme's roles, so the dashboard reads on a light
//! background too: 3.x wrote its labels in bright white.

use std::time::Duration;

use gpterminal_ui::components::{KeyHints, Look, Render, Status, Table};
use gpterminal_ui::style::{Glyphs, Role, Theme};
use gpterminal_ui::{layout, units};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::summary::{Budget, Day, Figures, Level, Month, Ranking, Summary};
use super::viewport::Viewport;

/// The least the layout holds at; anything smaller gets a notice.
const MIN_WIDTH: u16 = 40;
const MIN_HEIGHT: u16 = 10;

/// Columns before the content; the header and the footer take one.
const MARGIN: usize = 2;
const GAP: usize = 4;
/// Below this the days chart does not get a column of its own.
const MIN_CHART: usize = 40;
/// How far the tables may be squeezed beside the chart. Narrower, they go
/// under it, where they have the whole width.
const MIN_TABLES: usize = 36;
/// Longer bars are no easier to compare.
const MAX_BAR: usize = 48;
/// Narrower, a bar cannot tell days apart.
const MIN_BAR: usize = 4;
const MIN_GAUGE: usize = 10;
const MAX_GAUGE: usize = 40;

/// How the dashboard is drawn on this terminal.
#[derive(Debug, Clone, Copy)]
pub(super) struct Paint {
    pub theme: Theme,
    pub unicode: bool,
}

impl Paint {
    fn look(&self, width: usize) -> Look {
        Look::sized(self.theme, self.glyphs(), width)
    }

    fn glyphs(&self) -> &'static Glyphs {
        Glyphs::for_unicode(self.unicode)
    }

    fn style(&self, role: Role) -> Style {
        self.theme.style(role)
    }

    fn separator(&self) -> Span<'static> {
        Span::styled(format!(" {} ", self.glyphs().info), self.style(Role::Dim))
    }
}

pub(super) fn draw(
    frame: &mut Frame<'_>,
    summary: &Summary,
    paint: &Paint,
    viewport: &mut Viewport,
) {
    let area = frame.area();
    let width = usize::from(area.width);
    let height = usize::from(area.height);
    if area.width < MIN_WIDTH || area.height < MIN_HEIGHT {
        viewport.fit(0, 0);
        frame.render_widget(Paragraph::new(too_small(paint, width)), area);
        return;
    }
    let inner = width - MARGIN - 1;

    let mut pinned = vec![header(summary, paint), rule(paint, width)];
    pinned.extend(
        totals(summary, paint, inner)
            .into_iter()
            .map(|line| indent(line, MARGIN)),
    );
    pinned.push(Line::default());
    let body: Vec<Line<'static>> = body(summary, paint, inner)
        .into_iter()
        .map(|line| indent(line, MARGIN))
        .collect();

    // At most five rows of totals: with the header, the rule, the blank row
    // and the footer that is nine, and the smallest screen has ten.
    let pinned_height = pinned.len();
    let body_height = height.saturating_sub(pinned_height + 1);
    viewport.fit(body.len(), body_height);

    let rows = |y: usize, count: usize| Rect {
        x: area.x,
        y: area.y + to_u16(y),
        width: area.width,
        height: to_u16(count),
    };
    frame.render_widget(Paragraph::new(pinned), rows(0, pinned_height));
    let shown: Vec<Line<'static>> = body
        .into_iter()
        .skip(viewport.top())
        .take(body_height)
        .collect();
    frame.render_widget(Paragraph::new(shown), rows(pinned_height, body_height));
    frame.render_widget(
        Paragraph::new(footer(viewport, paint, width)),
        rows(height - 1, 1),
    );
}

fn to_u16(value: usize) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}

/// The size needed, read whole down to 11 columns, and on its own row the
/// way out, which a cut-off first row must not take along.
fn too_small(paint: &Paint, width: usize) -> Vec<Line<'static>> {
    [
        format!(" need {MIN_WIDTH}x{MIN_HEIGHT}"),
        " q quits".to_string(),
    ]
    .into_iter()
    .map(|text| {
        let line = Line::from(Span::styled(text, paint.style(Role::Dim)));
        layout::truncate(&line, width, paint.glyphs().ellipsis)
    })
    .collect()
}

fn indent(line: Line<'static>, columns: usize) -> Line<'static> {
    let mut indented = Line::from(" ".repeat(columns));
    indented.spans.extend(line.spans);
    indented
}

/// Text from `usage.json`, which anything may have written: a control
/// character in it must not reach the terminal as one.
fn clean(text: &str) -> String {
    layout::visible(text, 0).into_owned()
}

fn header(summary: &Summary, paint: &Paint) -> Line<'static> {
    let dim = paint.style(Role::Dim);
    Line::from(vec![
        Span::styled(" gpterminal stats", dim),
        paint.separator(),
        Span::styled(clean(&summary.month), dim),
    ])
}

fn rule(paint: &Paint, width: usize) -> Line<'static> {
    Line::from(vec![
        Span::raw(" "),
        Span::styled(
            paint
                .glyphs()
                .horizontal_rule
                .repeat(width.saturating_sub(2)),
            paint.style(Role::Dim),
        ),
    ])
}

fn footer(viewport: &Viewport, paint: &Paint, width: usize) -> Line<'static> {
    let arrows = if paint.unicode { "↑↓" } else { "up/down" };
    let position = viewport.scrolls().then(|| {
        let (first, last, length) = viewport.position();
        let dash = if paint.unicode { "–" } else { "-" };
        Span::styled(
            format!("{first}{dash}{last} of {length}"),
            paint.style(Role::Dim),
        )
    });
    let mut hints = vec![("q/esc", "quit")];
    if position.is_some() {
        hints.extend([
            (arrows, "scroll"),
            ("pgup/pgdn", "page"),
            ("home/end", "top/bottom"),
        ]);
    }
    let room = width
        .saturating_sub(2)
        .saturating_sub(position.as_ref().map_or(0, |span| span.width() + 2));
    let mut line = indent(KeyHints::new(hints).line(&paint.look(room)), 1);
    if let Some(position) = position {
        let used = layout::line_width(&line);
        line = layout::pad(line, width.saturating_sub(1 + position.width()).max(used));
        line.spans.push(position);
    }
    line
}

/// Seconds as the usage file counts them. A negative value from a
/// hand-edited file counts as none.
fn seconds(value: f64) -> String {
    units::duration(Duration::try_from_secs_f64(value).unwrap_or_default())
}

/// The first of `candidates` that fits `width`, the shortest cut down
/// otherwise. Each is the previous with something less important left out.
fn fitting(candidates: Vec<Line<'static>>, width: usize, paint: &Paint) -> Line<'static> {
    let mut last = Line::default();
    for candidate in candidates {
        if layout::line_width(&candidate) <= width {
            return candidate;
        }
        last = candidate;
    }
    layout::truncate(&last, width, paint.glyphs().ellipsis)
}

/// `first`, then each of `more` behind a separator, as long as it fits.
fn with_details(
    first: Vec<Span<'static>>,
    more: &[Vec<Span<'static>>],
    width: usize,
    paint: &Paint,
) -> Line<'static> {
    let mut candidates = Vec::new();
    for count in (0..=more.len()).rev() {
        let mut line = Line::from(first.clone());
        for detail in &more[..count] {
            line.spans.push(paint.separator());
            line.spans.extend(detail.iter().cloned());
        }
        candidates.push(line);
    }
    fitting(candidates, width, paint)
}

/// Wide enough for `budget` and `tokens`, the longest keys, and a gap.
const KEY_WIDTH: usize = 8;

/// The month's totals, one row each, keys dim. A row that would only say
/// that something was never used is left out; detail that does not fit the
/// width is dropped rather than wrapped, so the block keeps its height.
fn totals(summary: &Summary, paint: &Paint, width: usize) -> Vec<Line<'static>> {
    let room = width.saturating_sub(KEY_WIDTH);
    let plain = |text: String| vec![Span::styled(text, paint.style(Role::Body))];
    let detail = |text: String| vec![Span::styled(text, paint.style(Role::Dim))];
    let mut rows = Vec::new();

    let mut more = Vec::new();
    if summary.image_cost > 0.0 {
        more.push(detail(format!(
            "chat {}",
            units::cost(summary.cost - summary.image_cost)
        )));
        more.push(detail(format!(
            "images {}",
            units::cost(summary.image_cost)
        )));
    }
    rows.push((
        "cost",
        with_details(plain(units::cost(summary.cost)), &more, room, paint),
    ));

    if let Some(budget) = &summary.budget {
        rows.push(("budget", budget_line(budget, paint, room)));
    }

    let mut more = Vec::new();
    if summary.unpriced_calls > 0 {
        more.push(detail(format!("{} unpriced", summary.unpriced_calls)));
    }
    rows.push((
        "calls",
        with_details(plain(summary.calls.to_string()), &more, room, paint),
    ));

    let counts = &summary.tokens;
    let mut more = vec![
        detail(format!("{} in", units::tokens(counts.input))),
        detail(format!("{} out", units::tokens(counts.output))),
    ];
    if counts.cached_input > 0 {
        more.push(detail(format!(
            "{} cached",
            units::tokens(counts.cached_input)
        )));
    }
    if counts.cache_write > 0 {
        more.push(detail(format!(
            "{} written to the cache",
            units::tokens(counts.cache_write)
        )));
    }
    rows.push((
        "tokens",
        with_details(plain(units::tokens(counts.total())), &more, room, paint),
    ));

    let mut media = Vec::new();
    if summary.images > 0 {
        let noun = if summary.images == 1 {
            "image"
        } else {
            "images"
        };
        media.push(plain(format!("{} {noun}", summary.images)));
    }
    if summary.audio_seconds > 0.0 {
        media.push(plain(format!(
            "{} of audio",
            seconds(summary.audio_seconds)
        )));
    }
    if !media.is_empty() {
        let first = media.remove(0);
        rows.push(("media", with_details(first, &media, room, paint)));
    }

    rows.into_iter()
        .map(|(key, value)| {
            let mut line = layout::pad(
                Line::from(Span::styled(key, paint.style(Role::Dim))),
                KEY_WIDTH,
            );
            line.spans.extend(value.spans);
            line
        })
        .collect()
}

/// `██████████──────  61.7% of $2.00`, then `! near the limit` or
/// `✗ limit reached`: the level is always said in words, never only in the
/// colour of the gauge.
fn budget_line(budget: &Budget, paint: &Paint, width: usize) -> Line<'static> {
    let glyphs = paint.glyphs();
    let (fill, status) = match budget.level {
        Level::Within => (paint.style(Role::Body), None),
        Level::Near => (
            paint.style(Role::Caution),
            Some(format!("{} near the limit", glyphs.caution)),
        ),
        Level::Reached => (
            paint.style(Role::Danger),
            Some(format!("{} limit reached", glyphs.failure)),
        ),
    };
    let percent = format!("{:.1}%", budget.percent);
    let status = status.map(|text| Span::styled(text, fill));
    let with_status = |mut spans: Vec<Span<'static>>| {
        if let Some(status) = &status {
            spans.push(Span::raw("  "));
            spans.push(status.clone());
        }
        Line::from(spans)
    };
    let full = with_status(vec![Span::raw(format!(
        "{percent} of ${:.2}",
        budget.limit
    ))]);
    let mut candidates = Vec::new();
    let gauge_width = width
        .saturating_sub(layout::line_width(&full) + 2)
        .min(MAX_GAUGE);
    if gauge_width >= MIN_GAUGE {
        let mut line = gauge(budget.percent, gauge_width, fill, paint);
        line.spans.push(Span::raw("  "));
        line.spans.extend(full.spans.iter().cloned());
        candidates.push(line);
    }
    candidates.push(full);
    candidates.push(with_status(vec![Span::raw(percent.clone())]));
    candidates.push(Line::from(percent));
    fitting(candidates, width, paint)
}

fn gauge(percent: f64, width: usize, fill: Style, paint: &Paint) -> Line<'static> {
    let filled = bar(percent.clamp(0.0, 100.0), 100.0, width, paint.unicode);
    let track = width.saturating_sub(layout::width(&filled));
    Line::from(vec![
        Span::styled(filled, fill),
        Span::styled(
            paint.glyphs().horizontal_rule.repeat(track),
            paint.style(Role::Dim),
        ),
    ])
}

/// `value` against `max` as a bar of at most `width` columns, in eighths of
/// a column where the terminal has the block characters. Anything above
/// nothing shows at least a sliver.
fn bar(value: f64, max: f64, width: usize, unicode: bool) -> String {
    if value <= 0.0 || max <= 0.0 || width == 0 {
        return String::new();
    }
    let share = (value / max).min(1.0);
    let steps = if unicode { 8 } else { 1 };
    let units = ((share * (width * steps) as f64).round() as usize).max(1);
    if !unicode {
        return "#".repeat(units);
    }
    const EIGHTHS: [&str; 8] = ["", "▏", "▎", "▍", "▌", "▋", "▊", "▉"];
    let mut drawn = "█".repeat(units / 8);
    drawn.push_str(EIGHTHS[units % 8]);
    drawn
}

/// Everything below the totals.
fn body(summary: &Summary, paint: &Paint, width: usize) -> Vec<Line<'static>> {
    if summary.is_empty() {
        let look = paint.look(width);
        let mut lines = Status::info(format!(
            "no usage recorded for {} yet",
            clean(&summary.month)
        ))
        .render(&look)
        .lines;
        if !summary.months.is_empty() {
            lines.push(Line::default());
            lines.extend(months(&summary.months, paint, width));
        }
        return lines;
    }

    let rankings = |width: usize| -> Vec<Vec<Line<'static>>> {
        let mut sections = Vec::new();
        if !summary.commands.is_empty() {
            sections.push(ranking(
                "Commands",
                "command",
                &summary.commands,
                paint,
                width,
            ));
        }
        if !summary.models.is_empty() {
            sections.push(ranking("Models", "model", &summary.models, paint, width));
        }
        sections
    };
    let earlier =
        |width: usize| (!summary.months.is_empty()).then(|| months(&summary.months, paint, width));

    if !summary.days.is_empty() {
        // The tables as wide as they would like to be, but never so wide
        // that the chart is left too little. The chart then takes what it
        // needs and the right column the rest, where the bars of the months
        // can use it.
        let natural = widest(&stacked(rankings(width)));
        let right = natural.min(width.saturating_sub(GAP + MIN_CHART));
        if natural > 0 && right >= natural.min(MIN_TABLES) {
            let left = widest(&daily(&summary.days, paint, width - GAP - right));
            let right = width - GAP - left;
            let mut sections = rankings(right);
            sections.extend(earlier(right));
            return beside(daily(&summary.days, paint, left), stacked(sections), left);
        }
    }
    // One column, in the order 3.x listed them: where the money went first.
    let mut sections = rankings(width);
    if !summary.days.is_empty() {
        sections.push(daily(&summary.days, paint, width));
    }
    sections.extend(earlier(width));
    stacked(sections)
}

fn widest(lines: &[Line<'_>]) -> usize {
    lines.iter().map(layout::line_width).max().unwrap_or(0)
}

/// Sections one under the other, a blank row between them.
fn stacked(sections: Vec<Vec<Line<'static>>>) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for section in sections {
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        lines.extend(section);
    }
    lines
}

/// Two columns side by side, the left one `left` columns wide.
fn beside(
    left: Vec<Line<'static>>,
    right: Vec<Line<'static>>,
    left_width: usize,
) -> Vec<Line<'static>> {
    let rows = left.len().max(right.len());
    let mut left = left.into_iter();
    let mut right = right.into_iter();
    (0..rows)
        .map(|_| {
            let mut line = left.next().unwrap_or_default();
            match right.next() {
                Some(other) if !other.spans.is_empty() => {
                    line = layout::pad(line, left_width + GAP);
                    line.spans.extend(other.spans);
                }
                _ => {}
            }
            line
        })
        .collect()
}

fn title(text: &str, paint: &Paint) -> Line<'static> {
    Line::from(Span::styled(text.to_string(), paint.style(Role::Heading)))
}

/// One row per day with spending, a bar for its cost.
fn daily(days: &[Day], paint: &Paint, width: usize) -> Vec<Line<'static>> {
    let rows: Vec<(String, f64, Vec<Span<'static>>)> = days
        .iter()
        .map(|day| {
            let cost = Span::styled(units::cost(day.cost), paint.style(Role::Body));
            (clean(&day.date), day.cost, vec![cost])
        })
        .collect();
    let mut lines = vec![title("Days", paint)];
    lines.extend(bars(rows, paint, width));
    lines
}

/// This month against the ones before it.
fn months(months: &[Month], paint: &Paint, width: usize) -> Vec<Line<'static>> {
    let widest_of = |text: fn(&Month) -> String| {
        months
            .iter()
            .map(|month| text(month).len())
            .max()
            .unwrap_or(0)
    };
    let cost_width = widest_of(|month| units::cost(month.cost));
    let calls_width = widest_of(|month| month.calls.to_string());
    let rows: Vec<(String, f64, Vec<Span<'static>>)> = months
        .iter()
        .enumerate()
        .map(|(index, month)| {
            let mut after = vec![
                Span::styled(
                    format!("{:<cost_width$}", units::cost(month.cost)),
                    paint.style(Role::Body),
                ),
                Span::styled(
                    format!("  {:>calls_width$} calls", month.calls),
                    paint.style(Role::Dim),
                ),
            ];
            if index == 0 {
                after.push(Span::styled("  so far", paint.style(Role::Dim)));
            }
            (clean(&month.month), month.cost, after)
        })
        .collect();
    let mut lines = vec![title("Months", paint)];
    lines.extend(bars(rows, paint, width));
    lines
}

/// `label  bar  after` rows with the bars scaled to the largest value. The
/// bars are left out when the width leaves them too little room.
fn bars(
    rows: Vec<(String, f64, Vec<Span<'static>>)>,
    paint: &Paint,
    width: usize,
) -> Vec<Line<'static>> {
    let label_width = rows
        .iter()
        .map(|(label, ..)| layout::width(label))
        .max()
        .unwrap_or(0);
    let after_width = rows
        .iter()
        .map(|(_, _, after)| layout::line_width(&Line::from(after.clone())))
        .max()
        .unwrap_or(0);
    let max = rows.iter().map(|(_, value, _)| *value).fold(0.0, f64::max);
    let room = width.saturating_sub(label_width + 2 + 2 + after_width);
    let bar_width = room.min(MAX_BAR);
    let with_bars = bar_width >= MIN_BAR;
    rows.into_iter()
        .map(|(label, value, after)| {
            let mut line = layout::pad(
                Line::from(Span::styled(label, paint.style(Role::Dim))),
                label_width + 2,
            );
            if with_bars {
                let drawn = Line::from(Span::styled(
                    bar(value, max, bar_width, paint.unicode),
                    paint.style(Role::Body),
                ));
                line.spans.extend(layout::pad(drawn, bar_width + 2).spans);
            }
            line.spans.extend(after);
            layout::truncate(&line, width, paint.glyphs().ellipsis)
        })
        .collect()
}

/// What a command or model table shows of each row, most first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Detail {
    /// The tokens, and beside a cost the number of calls without a price.
    All,
    /// The tokens, and a `+` beside a cost that leaves calls out.
    MarkedCost,
    /// The `+`, no tokens: the totals still give them for the month.
    NoTokens,
}

/// A command or model table: most calls first, the rest in one row.
///
/// A name cut short leaves a row nobody can place: `template:explain` and
/// `template:standup` both become `template:…`. So a narrow table gives up
/// detail first, and its names are shortened only when that is not enough.
fn ranking(
    heading: &str,
    column: &str,
    ranking: &Ranking,
    paint: &Paint,
    width: usize,
) -> Vec<Line<'static>> {
    let unlimited = paint.look(usize::MAX);
    let mut table = table_of(column, ranking, paint, Detail::All);
    for detail in [Detail::MarkedCost, Detail::NoTokens] {
        if widest(&table.render(&unlimited).lines) <= width {
            break;
        }
        table = table_of(column, ranking, paint, detail);
    }
    let mut lines = vec![title(heading, paint)];
    lines.extend(table.render(&paint.look(width)).lines);
    lines
}

fn table_of(column: &str, ranking: &Ranking, paint: &Paint, detail: Detail) -> Table {
    let with_tokens = detail != Detail::NoTokens;
    let mut header = vec![column, "calls"];
    if with_tokens {
        header.push("tokens");
    }
    header.push("cost");
    let mut table = Table::new(header);
    let mut add = |name: String, figures: &Figures, style: Style| {
        let mut cells = vec![name, figures.calls.to_string()];
        if with_tokens {
            cells.push(units::tokens(figures.tokens));
        }
        cells.push(cost_of(figures, detail));
        table.row(cells.into_iter().map(|text| Span::styled(text, style)));
    };
    for row in &ranking.rows {
        add(row.name.clone(), &row.figures, paint.style(Role::Body));
    }
    if let Some((count, figures)) = &ranking.rest {
        add(format!("{count} more"), figures, paint.style(Role::Dim));
    }
    table
}

/// A cost never stands alone where part of the usage has none.
fn cost_of(figures: &Figures, detail: Detail) -> String {
    match figures.unpriced_calls {
        0 => units::cost(figures.cost),
        unpriced if unpriced >= figures.calls => "unpriced".to_string(),
        unpriced if detail == Detail::All => {
            format!("{} + {unpriced} unpriced", units::cost(figures.cost))
        }
        _ => format!("{}+", units::cost(figures.cost)),
    }
}

#[cfg(test)]
mod tests;
