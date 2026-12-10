//! The contents of `usage.json`.
//!
//! The fields 3.x wrote keep their names and meaning, so either version can
//! read the other's file. What 4.0 adds is written only when it has a value
//! and is ignored by 3.x: the cache token classes, the audio billed by the
//! minute, the calls no price was known for, usage per model, and a summary
//! of the months already closed.
//!
//! Counters saturate. The counts come from providers, custom servers
//! included, and from a file anyone can edit; one absurd number must not
//! bring the process down (or, in a release build, wrap around to a small
//! one).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::TokenUsage;
use crate::pricing::is_image_model;
use crate::system::iso_week;

/// How many closed months are kept.
const MONTHS_KEPT: usize = 12;

fn is_zero(count: &u64) -> bool {
    *count == 0
}

fn no_time(seconds: &f64) -> bool {
    *seconds == 0.0
}

/// Every prompt token of a call, cached or not.
fn prompt_tokens(usage: TokenUsage) -> u64 {
    usage
        .input
        .saturating_add(usage.cached_input)
        .saturating_add(usage.cache_write)
}

fn increase(counter: &mut u64, amount: u64) {
    *counter = counter.saturating_add(amount);
}

/// One month of usage.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageData {
    /// Local `YYYY-MM`.
    #[serde(default)]
    pub month: String,
    /// USD, every priced call together.
    #[serde(default)]
    pub total_cost: f64,
    /// Every prompt token, cached or not, as 3.x counted them.
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub calls: u64,
    /// The part of `total_cost` spent on image models.
    #[serde(default)]
    pub image_cost: f64,
    #[serde(default)]
    pub images_generated: u64,
    /// Local `YYYY-MM-DD` to USD.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub daily_costs: BTreeMap<String, f64>,
    /// By the command that made the calls (`chat`, `template:<name>`, …).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub command_usage: BTreeMap<String, Counters>,
    /// The part of `input_tokens` read from a prompt cache.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cached_input_tokens: u64,
    /// The part of `input_tokens` written to a prompt cache.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_write_tokens: u64,
    /// Calls to models without a known price. Their tokens are counted;
    /// their cost is not in `total_cost`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unpriced_calls: u64,
    /// Audio handled by the models billed by the minute, in seconds. Such
    /// calls count in `calls` and carry no tokens.
    #[serde(default, skip_serializing_if = "no_time")]
    pub audio_seconds: f64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_usage: BTreeMap<String, Counters>,
    /// Oldest first. 3.x discarded a month the moment the next one began.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub previous_months: Vec<MonthSummary>,
}

/// Usage of one command or one model within the month.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Counters {
    #[serde(default)]
    pub count: u64,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cost: f64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cached_input_tokens: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_write_tokens: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unpriced_calls: u64,
    #[serde(default, skip_serializing_if = "no_time")]
    pub audio_seconds: f64,
}

impl Counters {
    fn add(&mut self, usage: TokenUsage, cost: Option<f64>) {
        increase(&mut self.count, 1);
        increase(&mut self.input_tokens, prompt_tokens(usage));
        increase(&mut self.output_tokens, usage.output);
        increase(&mut self.cached_input_tokens, usage.cached_input);
        increase(&mut self.cache_write_tokens, usage.cache_write);
        match cost {
            Some(cost) => self.cost += cost,
            None => increase(&mut self.unpriced_calls, 1),
        }
    }

    /// Whether any of this usage has no cost attached.
    #[cfg(test)]
    pub fn has_unpriced(&self) -> bool {
        self.unpriced_calls > 0
    }
}

/// What is kept of a month once it is over.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MonthSummary {
    pub month: String,
    #[serde(default)]
    pub total_cost: f64,
    #[serde(default)]
    pub calls: u64,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
}

impl MonthSummary {
    fn of(data: &UsageData) -> MonthSummary {
        MonthSummary {
            month: data.month.clone(),
            total_cost: data.total_cost,
            calls: data.calls,
            input_tokens: data.input_tokens,
            output_tokens: data.output_tokens,
        }
    }

    fn absorb(&mut self, other: MonthSummary) {
        self.total_cost += other.total_cost;
        increase(&mut self.calls, other.calls);
        increase(&mut self.input_tokens, other.input_tokens);
        increase(&mut self.output_tokens, other.output_tokens);
    }
}

/// `(year, month)` of a `YYYY-MM` key; `None` for anything else.
fn year_and_month(key: &str) -> Option<(u32, u32)> {
    let (year, month) = key.split_once('-')?;
    let digits = |text: &str, count: usize| {
        text.len() == count && text.bytes().all(|byte| byte.is_ascii_digit())
    };
    if !(digits(year, 4) && digits(month, 2)) {
        return None;
    }
    let (year, month) = (year.parse().ok()?, month.parse().ok()?);
    (1..=12).contains(&month).then_some((year, month))
}

/// Whether `later` is the calendar month right after `earlier`.
fn follows(later: &str, earlier: &str) -> bool {
    match (year_and_month(later), year_and_month(earlier)) {
        (Some((year, 1)), Some((before, 12))) => year == before + 1,
        (Some((year, month)), Some((same, before))) => year == same && month == before + 1,
        _ => false,
    }
}

impl UsageData {
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    /// `total_cost` without the image models' share.
    pub fn chat_cost(&self) -> f64 {
        self.total_cost - self.image_cost
    }

    /// How much of `limit` is spent, in percent; `None` without a limit.
    pub fn percent_of(&self, limit: f64) -> Option<f64> {
        (limit > 0.0).then(|| self.total_cost / limit * 100.0)
    }

    /// `daily_costs` summed per ISO week (`2026-W50`). Keys that are not
    /// dates are skipped.
    pub fn weekly_costs(&self) -> BTreeMap<String, f64> {
        let mut weeks = BTreeMap::new();
        for (date, cost) in &self.daily_costs {
            if let Some(week) = iso_week(date) {
                *weeks.entry(week).or_insert(0.0) += cost;
            }
        }
        weeks
    }

    /// Starts `month`, the caller's local month, when the data belongs to
    /// an earlier one, keeping a summary of the month that ended.
    ///
    /// The month only moves forward. Around a month's end two processes
    /// with different local time zones (or one whose zone or clock steps
    /// back) disagree about which month it is; the one that is behind keeps
    /// counting in the month the file is already in. Going back would close
    /// the new month after a single call and count the old one from zero a
    /// second time. Only the month right after the caller's is taken as
    /// such a disagreement: anything else in the file (a month further
    /// ahead, left by a clock that was wrong, or text that is no month) is
    /// closed like a past month, so it cannot hold the counters for good.
    pub(super) fn roll_over(&mut self, month: &str) {
        if self.month == month || follows(&self.month, month) {
            return;
        }
        let mut previous_months = std::mem::take(&mut self.previous_months);
        if !self.month.is_empty() && (self.calls > 0 || self.total_cost > 0.0) {
            let closed = MonthSummary::of(self);
            // A month can be closed twice when the file went back and
            // forth: its two parts are one month.
            match previous_months
                .iter_mut()
                .find(|summary| summary.month == closed.month)
            {
                Some(summary) => summary.absorb(closed),
                None => previous_months.push(closed),
            }
            previous_months.sort_by(|a, b| a.month.cmp(&b.month));
            let excess = previous_months.len().saturating_sub(MONTHS_KEPT);
            previous_months.drain(..excess);
        }
        *self = UsageData {
            month: month.to_string(),
            previous_months,
            ..UsageData::default()
        };
    }

    /// Adds what one [`Entry`] recorded.
    pub(super) fn add(&mut self, entry: &Entry) {
        let command = entry.command.as_deref();
        match &entry.billed {
            Billed::Tokens { model, usage, cost } => {
                self.add_call(model, command, &entry.day, *usage, *cost);
            }
            Billed::Audio {
                model,
                seconds,
                cost,
            } => self.add_audio(model, command, &entry.day, *seconds, *cost),
            Billed::Images(count) => increase(&mut self.images_generated, *count),
        }
    }

    /// Adds one call to a model billed by the minute of audio. `cost` is
    /// `None` when no per-minute price is known.
    pub(super) fn add_audio(
        &mut self,
        model: &str,
        command: Option<&str>,
        day: &str,
        seconds: f64,
        cost: Option<f64>,
    ) {
        self.audio_seconds += seconds;
        if let Some(command) = command {
            self.command_usage
                .entry(command.to_string())
                .or_default()
                .audio_seconds += seconds;
        }
        self.model_usage
            .entry(model.to_string())
            .or_default()
            .audio_seconds += seconds;
        self.add_call(model, command, day, TokenUsage::default(), cost);
    }

    /// Adds one model call. `cost` is `None` for a model without a price.
    pub(super) fn add_call(
        &mut self,
        model: &str,
        command: Option<&str>,
        day: &str,
        usage: TokenUsage,
        cost: Option<f64>,
    ) {
        increase(&mut self.calls, 1);
        increase(&mut self.input_tokens, prompt_tokens(usage));
        increase(&mut self.output_tokens, usage.output);
        increase(&mut self.cached_input_tokens, usage.cached_input);
        increase(&mut self.cache_write_tokens, usage.cache_write);
        match cost {
            Some(cost) => {
                self.total_cost += cost;
                *self.daily_costs.entry(day.to_string()).or_insert(0.0) += cost;
                if is_image_model(model) {
                    self.image_cost += cost;
                }
            }
            None => increase(&mut self.unpriced_calls, 1),
        }
        if let Some(command) = command {
            self.command_usage
                .entry(command.to_string())
                .or_default()
                .add(usage, cost);
        }
        self.model_usage
            .entry(model.to_string())
            .or_default()
            .add(usage, cost);
    }
}

/// One thing the tracker was asked to count, kept in this form until it is
/// in the file: an entry that could not be written is added again to
/// whatever the file holds at the next attempt.
#[derive(Debug)]
pub(super) struct Entry {
    pub command: Option<String>,
    /// Local `YYYY-MM-DD`.
    pub day: String,
    pub billed: Billed,
}

#[derive(Debug)]
pub(super) enum Billed {
    Tokens {
        model: String,
        usage: TokenUsage,
        cost: Option<f64>,
    },
    Audio {
        model: String,
        seconds: f64,
        cost: Option<f64>,
    },
    Images(u64),
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `usage.json` as 3.3 wrote it.
    const FROM_3X: &str = r#"{
  "month": "2026-12",
  "total_cost": 1.23456,
  "input_tokens": 120000,
  "output_tokens": 45000,
  "calls": 37,
  "image_cost": 0.084,
  "images_generated": 2,
  "daily_costs": { "2026-12-01": 0.5, "2026-12-08": 0.73456 },
  "command_usage": {
    "chat": { "count": 20, "input_tokens": 80000, "output_tokens": 30000, "cost": 0.9 },
    "template:explain": { "count": 2, "input_tokens": 10000, "output_tokens": 5000, "cost": 0.05 }
  }
}"#;

    #[test]
    fn a_3x_file_loads_and_is_written_back_with_the_same_fields() {
        let data: UsageData = serde_json::from_str(FROM_3X).unwrap();
        assert_eq!(data.month, "2026-12");
        assert_eq!(data.calls, 37);
        assert_eq!(data.images_generated, 2);
        assert_eq!(data.command_usage["template:explain"].count, 2);
        assert_eq!(data.total_tokens(), 165_000);
        assert!((data.chat_cost() - 1.15056).abs() < 1e-9);

        let written = serde_json::to_value(&data).unwrap();
        let original: serde_json::Value = serde_json::from_str(FROM_3X).unwrap();
        assert_eq!(written, original);
    }

    #[test]
    fn an_empty_month_is_written_the_way_3x_wrote_it() {
        let data = UsageData {
            month: "2026-12".to_string(),
            ..UsageData::default()
        };
        assert_eq!(
            serde_json::to_string(&data).unwrap(),
            r#"{"month":"2026-12","total_cost":0.0,"input_tokens":0,"output_tokens":0,"calls":0,"image_cost":0.0,"images_generated":0}"#
        );
        assert_eq!(
            serde_json::from_str::<UsageData>("{}").unwrap(),
            UsageData::default()
        );
    }

    #[test]
    fn a_call_is_counted_in_every_view() {
        let mut data = UsageData::default();
        data.roll_over("2026-12");
        let usage = TokenUsage {
            input: 1_000,
            cached_input: 4_000,
            cache_write: 500,
            output: 200,
        };
        data.add_call(
            "claude-sonnet-5-5",
            Some("chat"),
            "2026-12-09",
            usage,
            Some(0.25),
        );
        data.add_call("claude-sonnet-5-5", None, "2026-12-09", usage, Some(0.25));

        assert_eq!(data.calls, 2);
        // 3.x's input figure was the whole prompt; the classes are parts of it.
        assert_eq!(data.input_tokens, 11_000);
        assert_eq!(data.cached_input_tokens, 8_000);
        assert_eq!(data.cache_write_tokens, 1_000);
        assert_eq!(data.output_tokens, 400);
        assert_eq!(data.total_cost, 0.5);
        assert_eq!(data.daily_costs["2026-12-09"], 0.5);
        assert_eq!(data.image_cost, 0.0);
        assert_eq!(data.command_usage["chat"].count, 1);
        assert_eq!(data.command_usage["chat"].input_tokens, 5_500);
        assert_eq!(data.command_usage["chat"].cost, 0.25);
        assert_eq!(data.model_usage["claude-sonnet-5-5"].count, 2);
        assert!(!data.model_usage["claude-sonnet-5-5"].has_unpriced());
    }

    #[test]
    fn an_unpriced_call_keeps_its_tokens_and_adds_no_cost() {
        let mut data = UsageData::default();
        let usage = TokenUsage {
            input: 700,
            output: 300,
            ..TokenUsage::default()
        };
        data.add_call("llama3.3:70b", Some("code"), "2026-12-09", usage, None);
        assert_eq!(data.calls, 1);
        assert_eq!(data.total_tokens(), 1_000);
        assert_eq!(data.total_cost, 0.0);
        assert_eq!(data.unpriced_calls, 1);
        assert!(data.daily_costs.is_empty());
        assert!(data.model_usage["llama3.3:70b"].has_unpriced());
        assert_eq!(data.command_usage["code"].unpriced_calls, 1);
    }

    #[test]
    fn image_models_also_count_toward_the_image_cost() {
        let mut data = UsageData::default();
        let usage = TokenUsage {
            input: 50,
            output: 4_000,
            ..TokenUsage::default()
        };
        data.add_call(
            "gpt-image-2.6-flare",
            Some("imagine"),
            "2026-12-09",
            usage,
            Some(0.12),
        );
        data.add_call(
            "gpt-6.2-sol",
            Some("imagine"),
            "2026-12-09",
            usage,
            Some(0.04),
        );
        assert_eq!(data.image_cost, 0.12);
        assert!((data.total_cost - 0.16).abs() < 1e-12);
        assert!((data.chat_cost() - 0.04).abs() < 1e-12);
        // 3.x left image calls out of both counters.
        assert_eq!(data.calls, 2);
        assert_eq!(data.command_usage["imagine"].count, 2);
    }

    #[test]
    fn a_new_month_starts_from_zero_and_keeps_a_summary_of_the_old_one() {
        let mut data: UsageData = serde_json::from_str(FROM_3X).unwrap();
        data.roll_over("2026-12");
        assert_eq!(data.calls, 37);

        data.roll_over("2027-01");
        assert_eq!(data.month, "2027-01");
        assert_eq!(data.calls, 0);
        assert_eq!(data.total_cost, 0.0);
        assert!(data.daily_costs.is_empty() && data.command_usage.is_empty());
        assert_eq!(
            data.previous_months,
            vec![MonthSummary {
                month: "2026-12".to_string(),
                total_cost: 1.23456,
                calls: 37,
                input_tokens: 120_000,
                output_tokens: 45_000,
            }]
        );

        // A month without usage leaves no summary behind.
        data.roll_over("2027-02");
        assert_eq!(data.previous_months.len(), 1);
    }

    #[test]
    fn only_the_last_twelve_months_are_kept() {
        let mut data = UsageData::default();
        let months = (1..=12)
            .map(|month| format!("2026-{month:02}"))
            .chain(["2027-01".to_string(), "2027-02".to_string()]);
        for month in months {
            data.roll_over(&month);
            data.add_call("gpt-6-luna", None, "day", TokenUsage::default(), Some(1.0));
        }
        data.roll_over("2027-03");
        let kept: Vec<&str> = data
            .previous_months
            .iter()
            .map(|m| m.month.as_str())
            .collect();
        assert_eq!(kept.len(), 12);
        assert_eq!(kept.first(), Some(&"2026-03"));
        assert_eq!(kept.last(), Some(&"2027-02"));
    }

    #[test]
    fn the_month_never_goes_back_to_the_one_before() {
        let mut data: UsageData = serde_json::from_str(FROM_3X).unwrap();
        data.roll_over("2027-01");
        data.add_call(
            "gpt-6-luna",
            None,
            "2027-01-01",
            TokenUsage::default(),
            Some(4.0),
        );

        // A process whose local month is still December (a zone further
        // west, a clock set back) counts on in January. A reset here would
        // close January after one call and start December from zero.
        data.roll_over("2026-12");
        assert_eq!(data.month, "2027-01");
        assert_eq!(data.calls, 1);
        data.add_call(
            "gpt-6-luna",
            None,
            "2026-12-31",
            TokenUsage::default(),
            Some(1.0),
        );
        data.roll_over("2027-01");
        assert_eq!(data.calls, 2);
        assert_eq!(data.total_cost, 5.0);
        assert_eq!(data.previous_months.len(), 1);
        assert_eq!(data.previous_months[0].month, "2026-12");
        assert_eq!(data.previous_months[0].calls, 37);
        assert_eq!(data.previous_months[0].total_cost, 1.23456);
    }

    #[test]
    fn a_month_further_ahead_or_unreadable_does_not_hold_the_counters() {
        // Written while the clock was a year wrong: one month ahead is a
        // time zone, thirteen are not.
        let mut data = UsageData {
            month: "2028-01".to_string(),
            calls: 3,
            total_cost: 2.0,
            ..UsageData::default()
        };
        data.roll_over("2026-12");
        assert_eq!(data.month, "2026-12");
        assert_eq!(data.calls, 0);
        assert_eq!(data.previous_months[0].month, "2028-01");

        for odd in ["2027-13", "soon", "2027-1", "27-01", ""] {
            let mut data = UsageData {
                month: odd.to_string(),
                calls: 1,
                ..UsageData::default()
            };
            data.roll_over("2026-12");
            assert_eq!(data.month, "2026-12", "{odd:?}");
            assert_eq!(data.calls, 0, "{odd:?}");
        }

        assert!(follows("2027-01", "2026-12"));
        assert!(follows("2026-06", "2026-05"));
        assert!(!follows("2027-01", "2025-12"));
        assert!(!follows("2026-12", "2027-01"));
        assert!(!follows("2026-07", "2026-05"));
    }

    #[test]
    fn a_month_closed_twice_is_one_summary() {
        let mut data = UsageData {
            month: "2026-11".to_string(),
            calls: 5,
            total_cost: 1.0,
            input_tokens: 100,
            output_tokens: 10,
            previous_months: vec![
                MonthSummary {
                    month: "2026-12".to_string(),
                    total_cost: 9.0,
                    calls: 1,
                    ..MonthSummary::default()
                },
                MonthSummary {
                    month: "2026-11".to_string(),
                    total_cost: 0.5,
                    calls: 1_000,
                    input_tokens: 7,
                    output_tokens: 3,
                },
            ],
            ..UsageData::default()
        };
        // Replacing the summary would throw the 1,000 calls away.
        data.roll_over("2027-02");
        assert_eq!(
            data.previous_months,
            vec![
                MonthSummary {
                    month: "2026-11".to_string(),
                    total_cost: 1.5,
                    calls: 1_005,
                    input_tokens: 107,
                    output_tokens: 13,
                },
                MonthSummary {
                    month: "2026-12".to_string(),
                    total_cost: 9.0,
                    calls: 1,
                    ..MonthSummary::default()
                },
            ]
        );
    }

    #[test]
    fn audio_calls_count_seconds_instead_of_tokens() {
        let mut data = UsageData::default();
        data.add_audio(
            "gpt-transcribe",
            Some("s2t"),
            "2026-12-09",
            90.0,
            Some(0.00675),
        );
        data.add_audio("local-whisper", Some("s2t"), "2026-12-09", 30.0, None);
        assert_eq!(data.calls, 2);
        assert_eq!(data.total_tokens(), 0);
        assert_eq!(data.audio_seconds, 120.0);
        assert_eq!(data.total_cost, 0.00675);
        assert_eq!(data.daily_costs["2026-12-09"], 0.00675);
        assert_eq!(data.unpriced_calls, 1);
        assert_eq!(data.command_usage["s2t"].count, 2);
        assert_eq!(data.command_usage["s2t"].audio_seconds, 120.0);
        assert_eq!(data.model_usage["gpt-transcribe"].audio_seconds, 90.0);
        assert!(data.model_usage["local-whisper"].has_unpriced());

        // 3.x reads the file past the new field, and a file without audio
        // does not mention it.
        let written = serde_json::to_value(&data).unwrap();
        assert_eq!(written["audio_seconds"], 120.0);
        assert_eq!(
            written["model_usage"]["gpt-transcribe"]["audio_seconds"],
            90.0
        );
        let silent = serde_json::to_string(&UsageData::default()).unwrap();
        assert!(!silent.contains("audio_seconds"));
    }

    #[test]
    fn counters_stop_at_the_largest_number_instead_of_overflowing() {
        let mut data: UsageData = serde_json::from_str(
            r#"{"month":"2026-12","input_tokens":18446744073709551615,"output_tokens":18446744073709551615,"calls":18446744073709551615}"#,
        )
        .unwrap();
        assert_eq!(data.total_tokens(), u64::MAX);
        let usage = TokenUsage {
            input: u64::MAX,
            cached_input: 1,
            cache_write: u64::MAX,
            output: 5,
        };
        data.add_call("gpt-6-luna", Some("chat"), "2026-12-09", usage, None);
        data.add_call("gpt-6-luna", Some("chat"), "2026-12-09", usage, None);
        assert_eq!(data.calls, u64::MAX);
        assert_eq!(data.input_tokens, u64::MAX);
        assert_eq!(data.output_tokens, u64::MAX);
        assert_eq!(data.cache_write_tokens, u64::MAX);
        assert_eq!(data.cached_input_tokens, 2);
        assert_eq!(data.command_usage["chat"].input_tokens, u64::MAX);
        assert_eq!(data.model_usage["gpt-6-luna"].count, 2);

        data.add(&Entry {
            command: None,
            day: "2026-12-09".to_string(),
            billed: Billed::Images(u64::MAX),
        });
        data.add(&Entry {
            command: None,
            day: "2026-12-09".to_string(),
            billed: Billed::Images(2),
        });
        assert_eq!(data.images_generated, u64::MAX);
        data.roll_over("2027-02");
        data.roll_over("2026-12");
        data.calls = 7;
        data.roll_over("2027-03");
        assert_eq!(data.previous_months[0].calls, u64::MAX);
    }

    #[test]
    fn weekly_costs_group_days_by_iso_week() {
        let mut data = UsageData::default();
        for (day, cost) in [
            ("2026-12-07", 0.25),
            ("2026-12-09", 0.5),
            ("2026-12-14", 1.0),
            ("not a date", 9.0),
        ] {
            data.daily_costs.insert(day.to_string(), cost);
        }
        let weeks = data.weekly_costs();
        assert_eq!(weeks.len(), 2);
        assert_eq!(weeks["2026-W50"], 0.75);
        assert_eq!(weeks["2026-W51"], 1.0);
    }

    #[test]
    fn the_share_of_a_limit_is_a_percentage() {
        let data = UsageData {
            total_cost: 1.234,
            ..UsageData::default()
        };
        assert!((data.percent_of(2.0).unwrap() - 61.7).abs() < 1e-9);
        assert_eq!(data.percent_of(0.0), None);
    }
}
