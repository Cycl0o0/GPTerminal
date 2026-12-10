//! `gpterminal stats`: what this month cost and where it went.
//!
//! The figures are the usage tracker's. Printed plainly they are a summary
//! with one table per breakdown; `--json` gives the same to a script and
//! `--tui` opens the dashboard of `gpterminal-tui`.
//!
//! Against 3.x: commands that made equally many calls come out in the same
//! order on every run (it printed them in map order), a long command name
//! such as `template:<name>` no longer breaks the columns, calls without a
//! known price are marked instead of being priced as another model, and the
//! months before this one are shown.

use std::collections::BTreeMap;
use std::process::ExitCode;

use gpterminal_core::Failure;
use gpterminal_core::usage::{Counters, MonthSummary, UsageData};
use gpterminal_ui::components::{Heading, KeyValues, Status, Table};
use gpterminal_ui::units;
use serde::Serialize;

use crate::cli::stats::StatsArgs;
use crate::context::Ctx;
use crate::json;

pub async fn run(ctx: &Ctx, args: &StatsArgs) -> anyhow::Result<ExitCode> {
    let usage = ctx.usage.usage();
    let cost_limit = ctx.settings.cost_limit();
    if args.tui {
        return dashboard(ctx, usage).await;
    }
    let out = ctx.term.out();
    if args.json {
        json::print(&out, &Report::of(&usage, cost_limit))?;
        return Ok(ExitCode::SUCCESS);
    }

    if nothing_recorded(&usage) {
        ctx.term.err().show(&Status::info(format!(
            "no usage recorded for {} yet",
            usage.month
        )))?;
        return Ok(ExitCode::SUCCESS);
    }
    out.show(&totals(&usage, cost_limit))?;
    let breakdowns = [
        ("Commands", "command", breakdown(&usage.command_usage)),
        ("Models", "model", breakdown(&usage.model_usage)),
    ];
    for (title, column, rows) in breakdowns {
        if !rows.is_empty() {
            out.show(&Heading::new(title))?;
            out.show(&usage_table(column, &rows))?;
        }
    }
    if !usage.daily_costs.is_empty() {
        out.show(&Heading::new("Days"))?;
        let mut days = Table::new(["day", "cost"]);
        for (day, cost) in &usage.daily_costs {
            days.row([day.clone(), units::cost(*cost)]);
        }
        out.show(&days)?;
    }
    if !usage.previous_months.is_empty() {
        out.show(&Heading::new("Earlier months"))?;
        out.show(&earlier_months(&usage.previous_months))?;
    }
    Ok(ExitCode::SUCCESS)
}

/// The full-screen dashboard. It draws on the terminal and reads its keys,
/// so without one there is nothing to open; 3.x failed there with
/// `could not open a new TTY`.
async fn dashboard(ctx: &Ctx, usage: UsageData) -> anyhow::Result<ExitCode> {
    if !ctx.term.is_interactive() {
        return Err(Failure::usage("the dashboard needs a terminal")
            .with_hint("`gpterminal stats` prints the same figures, `gpterminal stats --json` gives them to a script")
            .into());
    }
    let settings = ctx.settings.clone();
    let term = ctx.term.clone();
    let stop = ctx.interrupts.token();
    tokio::task::spawn_blocking(move || {
        gpterminal_tui::stats::run(&usage, &settings, &term, &stop)
    })
    .await??;
    Ok(ExitCode::SUCCESS)
}

fn nothing_recorded(usage: &UsageData) -> bool {
    usage.calls == 0
        && usage.images_generated == 0
        && usage.total_cost == 0.0
        && usage.previous_months.is_empty()
}

/// The month in a few rows. Rows that would only say zero for something
/// this installation never used are left out.
fn totals(usage: &UsageData, cost_limit: f64) -> KeyValues {
    let mut rows = KeyValues::new();
    rows.entry("month", usage.month.clone())
        .entry("cost", units::cost(usage.total_cost))
        .entry(
            "budget",
            match usage.percent_of(cost_limit) {
                Some(percent) => format!("${cost_limit:.2} ({percent:.1}% used)"),
                None => "unlimited".to_string(),
            },
        )
        .entry("calls", usage.calls.to_string())
        .entry(
            "tokens",
            format!(
                "{} ({} in, {} out)",
                usage.total_tokens(),
                usage.input_tokens,
                usage.output_tokens
            ),
        );
    if usage.images_generated > 0 {
        rows.entry(
            "images",
            format!(
                "{} ({})",
                usage.images_generated,
                units::cost(usage.image_cost)
            ),
        );
    }
    if usage.audio_seconds > 0.0 {
        rows.entry("audio", format!("{:.0}s", usage.audio_seconds));
    }
    if usage.unpriced_calls > 0 {
        rows.entry(
            "unpriced calls",
            format!(
                "{} (their models have no known price and add no cost)",
                usage.unpriced_calls
            ),
        );
    }
    rows
}

/// One command or model with what it used.
#[derive(Debug, Clone, PartialEq, Serialize)]
struct Row {
    name: String,
    calls: u64,
    input_tokens: u64,
    output_tokens: u64,
    cost: f64,
    /// Calls whose model has no known price; `cost` does not cover them.
    unpriced_calls: u64,
}

/// Most calls first; equal counts by name, so the order never changes
/// between two runs over the same file.
fn breakdown(usage: &BTreeMap<String, Counters>) -> Vec<Row> {
    let mut rows: Vec<Row> = usage
        .iter()
        .map(|(name, counters)| Row {
            name: name.clone(),
            calls: counters.count,
            input_tokens: counters.input_tokens,
            output_tokens: counters.output_tokens,
            cost: counters.cost,
            unpriced_calls: counters.unpriced_calls,
        })
        .collect();
    rows.sort_by(|a, b| b.calls.cmp(&a.calls).then_with(|| a.name.cmp(&b.name)));
    rows
}

fn usage_table(first_column: &str, rows: &[Row]) -> Table {
    let mut table = Table::new([first_column, "calls", "tokens", "cost"]);
    for row in rows {
        table.row([
            row.name.clone(),
            row.calls.to_string(),
            row.input_tokens
                .saturating_add(row.output_tokens)
                .to_string(),
            cost_of(row),
        ]);
    }
    table
}

/// A cost never stands alone where part of the usage has none: 3.x priced
/// every model it did not know as its cheapest one and showed the result to
/// four decimals.
fn cost_of(row: &Row) -> String {
    match row.unpriced_calls {
        0 => units::cost(row.cost),
        unpriced if unpriced >= row.calls => "unpriced".to_string(),
        unpriced => format!("{} + {unpriced} unpriced", units::cost(row.cost)),
    }
}

fn earlier_months(months: &[MonthSummary]) -> Table {
    let mut table = Table::new(["month", "calls", "tokens", "cost"]);
    for month in months.iter().rev() {
        table.row([
            month.month.clone(),
            month.calls.to_string(),
            month
                .input_tokens
                .saturating_add(month.output_tokens)
                .to_string(),
            units::cost(month.total_cost),
        ]);
    }
    table
}

/// `stats --json`. The names are those of `usage.json` where the figure is
/// the same; every member is always present.
#[derive(Debug, Serialize)]
struct Report<'u> {
    month: &'u str,
    total_cost: f64,
    chat_cost: f64,
    image_cost: f64,
    calls: u64,
    input_tokens: u64,
    cached_input_tokens: u64,
    cache_write_tokens: u64,
    output_tokens: u64,
    total_tokens: u64,
    images_generated: u64,
    audio_seconds: f64,
    unpriced_calls: u64,
    /// The `cost_limit` setting; 0 is no limit.
    cost_limit: f64,
    /// `null` without a limit.
    budget_used_percent: Option<f64>,
    commands: Vec<Row>,
    models: Vec<Row>,
    daily_costs: &'u BTreeMap<String, f64>,
    /// Oldest first.
    previous_months: &'u [MonthSummary],
}

impl<'u> Report<'u> {
    fn of(usage: &'u UsageData, cost_limit: f64) -> Report<'u> {
        Report {
            month: &usage.month,
            total_cost: usage.total_cost,
            chat_cost: usage.chat_cost(),
            image_cost: usage.image_cost,
            calls: usage.calls,
            input_tokens: usage.input_tokens,
            cached_input_tokens: usage.cached_input_tokens,
            cache_write_tokens: usage.cache_write_tokens,
            output_tokens: usage.output_tokens,
            total_tokens: usage.total_tokens(),
            images_generated: usage.images_generated,
            audio_seconds: usage.audio_seconds,
            unpriced_calls: usage.unpriced_calls,
            cost_limit,
            budget_used_percent: usage.percent_of(cost_limit),
            commands: breakdown(&usage.command_usage),
            models: breakdown(&usage.model_usage),
            daily_costs: &usage.daily_costs,
            previous_months: &usage.previous_months,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use gpterminal_core::MapEnv;
    use gpterminal_core::paths::CONFIG_DIR_VAR;
    use gpterminal_core::settings::Overrides;
    use gpterminal_ui::Capture;

    use super::*;
    use crate::context::load_settings;
    use crate::interrupt::Interrupts;
    use crate::report::failure_of;

    fn ctx(home: &Path, capture: &Capture) -> Ctx {
        let env = MapEnv::new().with(CONFIG_DIR_VAR, home.to_string_lossy());
        let loaded = load_settings(&env, &Overrides::default()).expect("settings load");
        Ctx::new(
            loaded,
            Arc::new(env),
            capture.term().clone(),
            Interrupts::new(),
        )
    }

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

    fn month() -> UsageData {
        UsageData {
            month: "2026-12".to_string(),
            total_cost: 1.23456,
            input_tokens: 120_000,
            output_tokens: 45_000,
            calls: 37,
            image_cost: 0.084,
            images_generated: 2,
            daily_costs: BTreeMap::from([
                ("2026-12-01".to_string(), 0.5),
                ("2026-12-08".to_string(), 0.73456),
            ]),
            command_usage: BTreeMap::from([
                ("review".to_string(), counters(5, (9_000, 1_000), 0.05, 0)),
                ("chat".to_string(), counters(20, (80_000, 30_000), 0.9, 0)),
                (
                    "template:explain-the-diff".to_string(),
                    counters(5, (10_000, 5_000), 0.02, 2),
                ),
                ("agent".to_string(), counters(7, (21_000, 9_000), 0.0, 7)),
            ]),
            unpriced_calls: 9,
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
                    total_cost: 3.5,
                    calls: 80,
                    input_tokens: 2_000,
                    output_tokens: 700,
                },
            ],
            ..UsageData::default()
        }
    }

    fn printed(component: &dyn gpterminal_ui::components::Render) -> String {
        let capture = Capture::plain();
        capture.term().out().show(component).expect("print");
        capture.out()
    }

    /// Fails the test unless the command ran and exited with status 0.
    #[track_caller]
    fn succeed(outcome: anyhow::Result<ExitCode>) {
        assert_eq!(
            format!("{:?}", outcome.expect("the command runs")),
            format!("{:?}", ExitCode::SUCCESS)
        );
    }

    #[test]
    fn commands_are_ordered_by_calls_and_then_by_name_in_aligned_columns() {
        let rows = breakdown(&month().command_usage);
        let names: Vec<&str> = rows.iter().map(|row| row.name.as_str()).collect();
        assert_eq!(
            names,
            ["chat", "agent", "review", "template:explain-the-diff"]
        );
        assert_eq!(
            printed(&usage_table("command", &rows)),
            "command                    calls  tokens  cost\n\
             chat                       20     110000  $0.90\n\
             agent                      7      30000   unpriced\n\
             review                     5      10000   $0.05\n\
             template:explain-the-diff  5      15000   $0.02 + 2 unpriced\n"
        );
    }

    #[test]
    fn the_totals_name_the_budget_and_what_has_no_price() {
        assert_eq!(
            printed(&totals(&month(), 2.0)),
            "month           2026-12\n\
             cost            $1.23\n\
             budget          $2.00 (61.7% used)\n\
             calls           37\n\
             tokens          165000 (120000 in, 45000 out)\n\
             images          2 ($0.084)\n\
             unpriced calls  9 (their models have no known price and add no cost)\n"
        );
        let quiet = UsageData {
            month: "2026-12".to_string(),
            calls: 1,
            ..UsageData::default()
        };
        assert_eq!(
            printed(&totals(&quiet, 0.0)),
            "month   2026-12\ncost    $0.00\nbudget  unlimited\ncalls   1\ntokens  0 (0 in, 0 out)\n"
        );
    }

    #[test]
    fn earlier_months_are_listed_newest_first() {
        assert_eq!(
            printed(&earlier_months(&month().previous_months)),
            "month    calls  tokens  cost\n\
             2026-11  80     2700    $3.50\n\
             2026-10  50     1500    $2.00\n"
        );
    }

    #[test]
    fn the_json_report_has_every_member_also_for_an_empty_month() {
        let empty = UsageData {
            month: "2026-12".to_string(),
            ..UsageData::default()
        };
        let report = serde_json::to_value(Report::of(&empty, 0.0)).expect("JSON");
        let members: Vec<&str> = report
            .as_object()
            .expect("an object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            members,
            [
                "audio_seconds",
                "budget_used_percent",
                "cache_write_tokens",
                "cached_input_tokens",
                "calls",
                "chat_cost",
                "commands",
                "cost_limit",
                "daily_costs",
                "image_cost",
                "images_generated",
                "input_tokens",
                "models",
                "month",
                "output_tokens",
                "previous_months",
                "total_cost",
                "total_tokens",
                "unpriced_calls",
            ]
        );
        assert!(report["budget_used_percent"].is_null());
        assert_eq!(report["commands"], serde_json::json!([]));

        let full = serde_json::to_value(Report::of(&month(), 2.0)).expect("JSON");
        assert_eq!(full["total_tokens"], 165_000);
        assert_eq!(full["commands"][0]["name"], "chat");
        assert_eq!(full["commands"][1]["unpriced_calls"], 7);
        assert_eq!(full["previous_months"][0]["month"], "2026-10");
        let percent = full["budget_used_percent"].as_f64().expect("a number");
        assert!((percent - 61.728).abs() < 0.001, "{percent}");
    }

    #[tokio::test]
    async fn the_recorded_month_is_read_from_the_state_directory() {
        let home = tempfile::tempdir().expect("tempdir");
        let empty = Capture::plain();
        let args = StatsArgs {
            tui: false,
            json: false,
        };
        succeed(run(&ctx(home.path(), &empty), &args).await);
        assert_eq!(empty.out(), "");
        assert!(
            empty.err().starts_with("· no usage recorded for "),
            "{}",
            empty.err()
        );

        // The tracker keeps a file whose month is the current one.
        let quiet = Capture::plain();
        let seeded = ctx(home.path(), &quiet);
        let mut recorded = month();
        recorded.month = seeded.clock.local_now().month();
        std::fs::write(
            seeded.paths.usage_file(),
            serde_json::to_string(&recorded).expect("JSON"),
        )
        .expect("write usage");

        let capture = Capture::plain();
        succeed(run(&ctx(home.path(), &capture), &args).await);
        let shown = capture.out();
        for heading in ["\nCommands\n", "\nDays\n", "\nEarlier months\n"] {
            assert!(shown.contains(heading), "{shown}");
        }
        assert!(!shown.contains("\nModels\n"), "{shown}");
        assert!(shown.contains("2026-12-08  $0.735\n"), "{shown}");
        assert_eq!(capture.err(), "");
    }

    #[tokio::test]
    async fn the_json_report_stays_json_whatever_a_command_is_called() {
        // A template gives its command its name, and here that name holds a
        // right-to-left override: written raw by the serialiser, spelled
        // `\u{202e}` by the printer, which no JSON parser takes.
        let name = "template:\u{202e}txt.exe";
        let home = tempfile::tempdir().expect("tempdir");
        let quiet = Capture::plain();
        let seeded = ctx(home.path(), &quiet);
        let mut recorded = month();
        recorded.month = seeded.clock.local_now().month();
        recorded
            .command_usage
            .insert(name.to_string(), counters(40, (1, 1), 0.0, 0));
        std::fs::write(
            seeded.paths.usage_file(),
            serde_json::to_string(&recorded).expect("JSON"),
        )
        .expect("write usage");

        let capture = Capture::plain();
        let args = StatsArgs {
            tui: false,
            json: true,
        };
        succeed(run(&ctx(home.path(), &capture), &args).await);
        assert!(capture.out().is_ascii(), "{}", capture.out());
        let report: serde_json::Value = serde_json::from_str(&capture.out()).expect("JSON");
        assert_eq!(report["commands"][0]["name"], name);
    }

    #[tokio::test]
    async fn the_dashboard_is_refused_without_a_terminal() {
        let home = tempfile::tempdir().expect("tempdir");
        let capture = Capture::plain();
        let refused = run(
            &ctx(home.path(), &capture),
            &StatsArgs {
                tui: true,
                json: false,
            },
        )
        .await
        .expect_err("nothing to draw on");
        let failure = failure_of(refused);
        assert_eq!(failure.message(), "the dashboard needs a terminal");
        assert_eq!(failure.exit_code(), 2);
        assert!(failure.hint().is_some_and(|hint| hint.contains("--json")));
    }
}
