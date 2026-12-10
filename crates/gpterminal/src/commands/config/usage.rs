use std::collections::BTreeMap;
use std::process::ExitCode;

use gpterminal_core::usage::UsageData;
use gpterminal_ui::components::{KeyValues, Status};
use gpterminal_ui::units;

use super::caution_about_ignored_file;
use crate::cli::config::UsageArgs;
use crate::context::Ctx;

pub fn run(ctx: &Ctx, args: &UsageArgs) -> anyhow::Result<ExitCode> {
    caution_about_ignored_file(ctx)?;
    let usage = ctx.usage.usage();
    let out = ctx.term.out();
    if args.daily {
        show_costs(
            ctx,
            &usage.daily_costs,
            "no costs recorded for a day of this month yet",
        )?;
    } else if args.weekly {
        show_costs(
            ctx,
            &usage.weekly_costs(),
            "no costs recorded for a week of this month yet",
        )?;
    } else {
        out.show(&summary(&usage, ctx.settings.cost_limit()))?;
    }
    Ok(ExitCode::SUCCESS)
}

/// One line per period, oldest first.
fn show_costs(ctx: &Ctx, costs: &BTreeMap<String, f64>, when_empty: &str) -> anyhow::Result<()> {
    if costs.is_empty() {
        ctx.term.err().show(&Status::info(when_empty))?;
        return Ok(());
    }
    let mut rows = KeyValues::new();
    for (period, cost) in costs {
        rows.entry(period.clone(), units::cost(*cost));
    }
    ctx.term.out().show(&rows)?;
    Ok(())
}

/// The month so far. Rows that would only say zero for something this
/// installation never used (cached tokens, audio, unpriced calls) are left
/// out.
fn summary(usage: &UsageData, cost_limit: f64) -> KeyValues {
    let mut rows = KeyValues::new();
    rows.entry("month", usage.month.clone())
        .entry("calls", usage.calls.to_string())
        .entry("input tokens", usage.input_tokens.to_string());
    if usage.cached_input_tokens > 0 {
        rows.entry("cached input tokens", usage.cached_input_tokens.to_string());
    }
    if usage.cache_write_tokens > 0 {
        rows.entry("cache write tokens", usage.cache_write_tokens.to_string());
    }
    rows.entry("output tokens", usage.output_tokens.to_string())
        .entry("images", usage.images_generated.to_string());
    if usage.audio_seconds > 0.0 {
        rows.entry("audio", format!("{:.0}s", usage.audio_seconds));
    }
    rows.entry("chat cost", units::cost(usage.chat_cost()))
        .entry("image cost", units::cost(usage.image_cost))
        .entry("total cost", units::cost(usage.total_cost));
    if usage.unpriced_calls > 0 {
        rows.entry(
            "unpriced calls",
            format!(
                "{} (their models have no known price and add no cost)",
                usage.unpriced_calls
            ),
        );
    }
    rows.entry(
        "budget",
        match usage.percent_of(cost_limit) {
            Some(percent) => format!("${cost_limit:.2} ({percent:.1}% used)"),
            None => "unlimited".to_string(),
        },
    );
    rows
}
