//! The month's figures in the order the dashboard shows them.
//!
//! 3.x listed every command in map order, so commands with equal counts
//! changed places between runs, kept a per-day call count it never filled
//! in, and capped the days at 30 although a month never has more than 31.

use gpterminal_core::usage::{Counters, UsageData};

/// The commands and models listed one by one; the rest share one row.
pub(super) const TOP: usize = 10;

pub(super) struct Summary {
    pub month: String,
    pub cost: f64,
    pub calls: u64,
    /// Calls to models without a known price, whose cost is not in `cost`.
    pub unpriced_calls: u64,
    pub tokens: Tokens,
    pub images: u64,
    pub image_cost: f64,
    pub audio_seconds: f64,
    /// `None` without a `cost_limit`.
    pub budget: Option<Budget>,
    /// Oldest first.
    pub days: Vec<Day>,
    pub commands: Ranking,
    pub models: Ranking,
    /// This month and the ones before it, newest first. Empty when no
    /// earlier month is kept: a comparison with nothing is no comparison.
    pub months: Vec<Month>,
}

pub(super) struct Tokens {
    /// Every prompt token, cached or not.
    pub input: u64,
    pub output: u64,
    pub cached_input: u64,
    pub cache_write: u64,
}

impl Tokens {
    pub fn total(&self) -> u64 {
        self.input.saturating_add(self.output)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Budget {
    pub limit: f64,
    pub percent: f64,
    pub level: Level,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Level {
    Within,
    /// At or past the `warn_threshold` percentage.
    Near,
    /// Requests are refused until the month ends or the limit is raised.
    Reached,
}

impl Budget {
    /// Mirrors the tracker: it warns from `warn_threshold` percent on and
    /// refuses requests once spending reaches the limit.
    fn of(spent: f64, limit: f64, warn_threshold: f64) -> Option<Budget> {
        if limit <= 0.0 {
            return None;
        }
        let percent = spent / limit * 100.0;
        let level = if spent >= limit {
            Level::Reached
        } else if percent >= warn_threshold {
            Level::Near
        } else {
            Level::Within
        };
        Some(Budget {
            limit,
            percent,
            level,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Day {
    /// The key of `daily_costs`, normally `YYYY-MM-DD`.
    pub date: String,
    pub cost: f64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Figures {
    pub calls: u64,
    pub tokens: u64,
    pub cost: f64,
    pub unpriced_calls: u64,
}

impl Figures {
    fn of(counters: &Counters) -> Figures {
        Figures {
            calls: counters.count,
            tokens: counters.input_tokens.saturating_add(counters.output_tokens),
            cost: counters.cost,
            unpriced_calls: counters.unpriced_calls,
        }
    }

    fn add(&mut self, other: &Figures) {
        self.calls = self.calls.saturating_add(other.calls);
        self.tokens = self.tokens.saturating_add(other.tokens);
        self.cost += other.cost;
        self.unpriced_calls = self.unpriced_calls.saturating_add(other.unpriced_calls);
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Row {
    pub name: String,
    pub figures: Figures,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Ranking {
    /// Most calls first; equal counts by name.
    pub rows: Vec<Row>,
    /// How many names are left out of `rows`, and what they add up to.
    pub rest: Option<(usize, Figures)>,
}

impl Ranking {
    fn of<'a>(usage: impl IntoIterator<Item = (&'a String, &'a Counters)>) -> Ranking {
        let mut rows: Vec<Row> = usage
            .into_iter()
            .map(|(name, counters)| Row {
                name: name.clone(),
                figures: Figures::of(counters),
            })
            .collect();
        rows.sort_by(|a, b| {
            b.figures
                .calls
                .cmp(&a.figures.calls)
                .then_with(|| a.name.cmp(&b.name))
        });
        // Folding a single name would only trade its name for a count.
        if rows.len() <= TOP + 1 {
            return Ranking { rows, rest: None };
        }
        let folded = rows.split_off(TOP);
        let mut rest = Figures::default();
        for row in &folded {
            rest.add(&row.figures);
        }
        Ranking {
            rows,
            rest: Some((folded.len(), rest)),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Month {
    pub month: String,
    pub cost: f64,
    pub calls: u64,
}

impl Summary {
    /// `cost_limit` and `warn_threshold` are the settings of those names.
    pub fn of(usage: &UsageData, cost_limit: f64, warn_threshold: f64) -> Summary {
        let mut months = Vec::new();
        if !usage.previous_months.is_empty() {
            months.push(Month {
                month: usage.month.clone(),
                cost: usage.total_cost,
                calls: usage.calls,
            });
            months.extend(usage.previous_months.iter().rev().map(|summary| Month {
                month: summary.month.clone(),
                cost: summary.total_cost,
                calls: summary.calls,
            }));
        }
        Summary {
            month: usage.month.clone(),
            cost: usage.total_cost,
            calls: usage.calls,
            unpriced_calls: usage.unpriced_calls,
            tokens: Tokens {
                input: usage.input_tokens,
                output: usage.output_tokens,
                cached_input: usage.cached_input_tokens,
                cache_write: usage.cache_write_tokens,
            },
            images: usage.images_generated,
            image_cost: usage.image_cost,
            audio_seconds: usage.audio_seconds,
            budget: Budget::of(usage.total_cost, cost_limit, warn_threshold),
            days: usage
                .daily_costs
                .iter()
                .map(|(date, cost)| Day {
                    date: date.clone(),
                    cost: *cost,
                })
                .collect(),
            commands: Ranking::of(&usage.command_usage),
            models: Ranking::of(&usage.model_usage),
            months,
        }
    }

    /// Nothing was used this month.
    pub fn is_empty(&self) -> bool {
        self.calls == 0 && self.images == 0 && self.cost == 0.0
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use gpterminal_core::usage::MonthSummary;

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

    fn names(ranking: &Ranking) -> Vec<&str> {
        ranking.rows.iter().map(|row| row.name.as_str()).collect()
    }

    #[test]
    fn commands_with_equal_counts_are_ordered_by_name_on_every_run() {
        // Inserted in an order that is neither the sorted one nor its
        // reverse, so neither the map's order nor a reversal passes.
        let usage: BTreeMap<String, Counters> = [
            ("review", 5),
            ("chat", 20),
            ("template:explain", 5),
            ("agent", 5),
            ("fix", 7),
        ]
        .into_iter()
        .map(|(name, count)| (name.to_string(), counters(count, (1, 1), 0.0, 0)))
        .collect();
        let ranking = Ranking::of(&usage);
        assert_eq!(
            names(&ranking),
            ["chat", "fix", "agent", "review", "template:explain"]
        );
        assert_eq!(ranking.rest, None);
    }

    #[test]
    fn past_the_top_ten_the_rest_shares_one_row_that_adds_up() {
        let usage: BTreeMap<String, Counters> = (1..=13u64)
            .map(|n| {
                (
                    format!("template:t{n:02}"),
                    counters(n, (100 * n, 10 * n), 0.01 * n as f64, n % 2),
                )
            })
            .collect();
        let ranking = Ranking::of(&usage);
        assert_eq!(ranking.rows.len(), TOP);
        assert_eq!(ranking.rows[0].name, "template:t13");
        assert_eq!(ranking.rows[TOP - 1].name, "template:t04");
        let (count, rest) = ranking.rest.expect("three names folded");
        assert_eq!(count, 3);
        assert_eq!(rest.calls, 1 + 2 + 3);
        assert_eq!(rest.tokens, 110 * (1 + 2 + 3));
        assert!((rest.cost - 0.06).abs() < 1e-9, "{}", rest.cost);
        assert_eq!(rest.unpriced_calls, 2);

        let shown: u64 = ranking.rows.iter().map(|row| row.figures.calls).sum();
        assert_eq!(shown + rest.calls, (1..=13).sum::<u64>());
    }

    #[test]
    fn one_name_past_the_top_ten_is_listed_rather_than_folded() {
        let usage: BTreeMap<String, Counters> = (1..=11u64)
            .map(|n| (format!("m{n:02}"), counters(n, (0, 0), 0.0, 0)))
            .collect();
        let ranking = Ranking::of(&usage);
        assert_eq!(ranking.rows.len(), 11);
        assert_eq!(ranking.rest, None);
    }

    #[test]
    fn every_day_of_the_month_is_kept_in_date_order() {
        let usage = UsageData {
            month: "2026-12".to_string(),
            daily_costs: (1..=31)
                .rev()
                .map(|day| (format!("2026-12-{day:02}"), f64::from(day)))
                .collect(),
            ..UsageData::default()
        };
        let summary = Summary::of(&usage, 0.0, 80.0);
        assert_eq!(summary.days.len(), 31);
        assert_eq!(summary.days[0].date, "2026-12-01");
        assert_eq!(summary.days[30].date, "2026-12-31");
        assert_eq!(summary.days[30].cost, 31.0);
    }

    #[test]
    fn the_budget_level_follows_the_warning_threshold_and_the_limit() {
        let level = |spent: f64| Budget::of(spent, 2.0, 80.0).map(|budget| budget.level);
        assert_eq!(level(1.5), Some(Level::Within));
        assert_eq!(level(1.6), Some(Level::Near));
        assert_eq!(level(1.99), Some(Level::Near));
        assert_eq!(level(2.0), Some(Level::Reached));
        assert_eq!(level(3.0), Some(Level::Reached));
        assert_eq!(Budget::of(5.0, 0.0, 80.0), None);

        let budget = Budget::of(1.23456, 2.0, 80.0).expect("a limit");
        assert!((budget.percent - 61.728).abs() < 1e-9, "{}", budget.percent);
    }

    #[test]
    fn earlier_months_are_compared_with_this_one_newest_first() {
        let month = |name: &str, cost: f64, calls: u64| MonthSummary {
            month: name.to_string(),
            total_cost: cost,
            calls,
            input_tokens: 0,
            output_tokens: 0,
        };
        let mut usage = UsageData {
            month: "2026-12".to_string(),
            total_cost: 1.0,
            calls: 4,
            ..UsageData::default()
        };
        assert!(Summary::of(&usage, 0.0, 80.0).months.is_empty());

        usage.previous_months = vec![month("2026-10", 2.0, 50), month("2026-11", 3.5, 80)];
        let months = Summary::of(&usage, 0.0, 80.0).months;
        let order: Vec<&str> = months.iter().map(|month| month.month.as_str()).collect();
        assert_eq!(order, ["2026-12", "2026-11", "2026-10"]);
        assert_eq!(months[0].calls, 4);
        assert_eq!(months[1].cost, 3.5);
    }

    #[test]
    fn a_month_with_only_images_is_not_empty() {
        let mut usage = UsageData {
            month: "2026-12".to_string(),
            ..UsageData::default()
        };
        assert!(Summary::of(&usage, 0.0, 80.0).is_empty());
        usage.images_generated = 1;
        assert!(!Summary::of(&usage, 0.0, 80.0).is_empty());
    }
}
