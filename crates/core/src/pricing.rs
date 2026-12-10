//! What a model call costs.
//!
//! 3.x knew two prices and charged every other model as `gpt-4o-mini`, so
//! costs and the monthly limit were wrong for most configurations. Here a
//! model is either in the tables below, priced by the user's `model_prices`
//! setting, or unpriced: its usage is still recorded, no cost is invented
//! for it, and it does not count toward `cost_limit`.
//!
//! The tables are the vendors' own prices and apply to the vendors' own
//! endpoints. What a gateway charges, or whether a server on this machine
//! that answers to a listed name costs anything, is not known here: a call
//! to any other endpoint is priced by `model_prices` alone and is unpriced
//! without an entry there.

use std::collections::BTreeMap;
use std::time::Duration;

use crate::settings::{EndpointKind, ModelPrice};
use crate::usage::TokenUsage;

/// The day the embedded prices were read from the providers' price pages.
#[cfg(test)]
const PRICES_AS_OF: &str = "2026-12-09";

/// USD per million tokens, one rate per class a provider bills separately.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Rates {
    input: f64,
    cached_input: f64,
    cache_write: f64,
    output: f64,
}

impl Rates {
    fn cost(&self, usage: TokenUsage) -> f64 {
        (usage.input as f64 * self.input
            + usage.cached_input as f64 * self.cached_input
            + usage.cache_write as f64 * self.cache_write
            + usage.output as f64 * self.output)
            / 1_000_000.0
    }
}

impl From<ModelPrice> for Rates {
    fn from(price: ModelPrice) -> Self {
        Rates {
            input: price.input,
            cached_input: price.cached_input.unwrap_or(price.input),
            cache_write: price.cache_write.unwrap_or(price.input),
            output: price.output,
        }
    }
}

struct Listed {
    model: &'static str,
    /// The first day (`YYYY-MM-DD`) this card is charged; empty for one
    /// already in force when the table was written.
    since: &'static str,
    rates: Rates,
    /// Requests whose prompt (every input class together) is longer than
    /// this many tokens are billed whole at the second card.
    long_prompt: Option<(u64, Rates)>,
}

const fn rates(input: f64, cached_input: f64, cache_write: f64, output: f64) -> Rates {
    Rates {
        input,
        cached_input,
        cache_write,
        output,
    }
}

const fn flat(model: &'static str, rates: Rates) -> Listed {
    Listed {
        model,
        since: "",
        rates,
        long_prompt: None,
    }
}

const fn tiered(model: &'static str, rates: Rates, above: u64, long: Rates) -> Listed {
    Listed {
        model,
        since: "",
        rates,
        long_prompt: Some((above, long)),
    }
}

/// A card a provider has announced for a later day. It replaces the model's
/// earlier card from that day on, so the table needs no release on the day
/// a price changes.
const fn from_day(since: &'static str, card: Listed) -> Listed {
    Listed {
        model: card.model,
        since,
        rates: card.rates,
        long_prompt: card.long_prompt,
    }
}

/// OpenAI's long-context rule: above 272K input tokens "input and cache
/// rates double and output costs 1.5 times the short-context rate for the
/// full request".
const fn openai(model: &'static str, short: Rates) -> Listed {
    tiered(
        model,
        short,
        272_000,
        rates(
            short.input * 2.0,
            short.cached_input * 2.0,
            short.cache_write * 2.0,
            short.output * 1.5,
        ),
    )
}

/// Standard-tier list prices as of [`PRICES_AS_OF`]. Columns: input, cache
/// read, cache write, output. Where a provider has no cache-write price the
/// input price stands in, because that is what such tokens are billed as.
/// Anthropic's cache write is the five-minute one, the only kind requested.
const TABLE: &[Listed] = &[
    flat("claude-fable-5-2", rates(8.0, 0.20, 10.0, 40.0)),
    flat("claude-opus-5-5", rates(4.0, 0.20, 5.0, 20.0)),
    flat("claude-sonnet-5-5", rates(2.0, 0.10, 2.50, 10.0)),
    tiered(
        "claude-haiku-5-5",
        rates(0.10, 0.01, 0.125, 0.50),
        100_000,
        rates(0.50, 0.05, 0.625, 2.50),
    ),
    flat("claude-fable-5-1", rates(10.0, 0.25, 12.50, 50.0)),
    flat("claude-fable-5", rates(10.0, 1.0, 12.50, 50.0)),
    flat("claude-opus-5", rates(5.0, 0.50, 6.25, 25.0)),
    flat("claude-opus-4-8", rates(5.0, 0.50, 6.25, 25.0)),
    flat("claude-opus-4-7", rates(5.0, 0.50, 6.25, 25.0)),
    flat("claude-opus-4-6", rates(5.0, 0.50, 6.25, 25.0)),
    flat("claude-sonnet-5", rates(2.0, 0.20, 2.50, 10.0)),
    flat("claude-sonnet-4-6", rates(3.0, 0.30, 3.75, 15.0)),
    flat("claude-haiku-4-5", rates(1.0, 0.10, 1.25, 5.0)),
    openai("gpt-6.2-astra", rates(8.0, 0.40, 10.0, 40.0)),
    openai("gpt-6.2-sol", rates(2.0, 0.10, 2.50, 10.0)),
    openai("gpt-6.1-terra", rates(1.0, 0.05, 1.25, 5.0)),
    openai("gpt-6-luna", rates(0.10, 0.01, 0.125, 0.50)),
    openai("gpt-6-astra", rates(10.0, 1.0, 12.50, 50.0)),
    openai("gpt-6.1-sol", rates(2.0, 0.10, 2.50, 10.0)),
    openai("gpt-6-sol", rates(2.0, 0.20, 2.50, 10.0)),
    openai("gpt-5.6-sol", rates(5.0, 0.50, 6.25, 30.0)),
    openai("gpt-5.6-terra", rates(2.0, 0.20, 2.50, 12.0)),
    openai("gpt-5.6-luna", rates(0.20, 0.02, 0.25, 1.20)),
    openai("gpt-5.5", rates(5.0, 0.50, 5.0, 30.0)),
    openai("gpt-5.4", rates(2.50, 0.25, 2.50, 15.0)),
    flat("gpt-5.4-mini", rates(0.75, 0.075, 0.75, 4.50)),
    flat("gpt-5.2", rates(1.75, 0.175, 1.75, 14.0)),
    flat("gpt-4.1", rates(2.0, 0.50, 2.0, 8.0)),
    flat("gpt-4.1-mini", rates(0.40, 0.10, 0.40, 1.60)),
    flat("gpt-4o", rates(2.50, 1.25, 2.50, 10.0)),
    flat("gpt-4o-mini", rates(0.15, 0.075, 0.15, 0.60)),
    flat("gemini-4-carbon", rates(4.0, 0.20, 4.0, 20.0)),
    flat("gemini-4-neon", rates(3.0, 0.15, 3.0, 15.0)),
    flat("gemini-4-hydrogen", rates(1.50, 0.075, 1.50, 7.50)),
    // Introductory rates "through 2026-12-31", then twice as much.
    flat("gemini-3.8-flash", rates(0.75, 0.075, 0.75, 3.75)),
    from_day(
        "2027-01-01",
        flat("gemini-3.8-flash", rates(1.50, 0.15, 1.50, 7.50)),
    ),
    flat("gemini-3.6-flash", rates(0.75, 0.075, 0.75, 3.75)),
    from_day(
        "2027-01-01",
        flat("gemini-3.6-flash", rates(1.50, 0.15, 1.50, 7.50)),
    ),
    flat("gemini-3.5-flash-lite", rates(0.30, 0.03, 0.30, 2.50)),
    flat("gemini-3.1-flash-lite", rates(0.25, 0.025, 0.25, 1.50)),
    tiered(
        "gemini-3.1-pro-preview",
        rates(2.0, 0.20, 2.0, 12.0),
        200_000,
        rates(4.0, 0.40, 4.0, 18.0),
    ),
    flat("gemini-2.5-flash-lite", rates(0.10, 0.01, 0.10, 0.40)),
    // Image models bill text input and image output by the token.
    flat("gpt-image-2.6-flare", rates(5.0, 5.0, 5.0, 30.0)),
    flat("gpt-image-2.6-sunburst", rates(5.0, 5.0, 5.0, 30.0)),
    flat("gpt-image-2.5-flare", rates(5.0, 5.0, 5.0, 30.0)),
    flat("gpt-image-2.5-sunburst", rates(5.0, 5.0, 5.0, 30.0)),
    flat("gpt-image-2", rates(5.0, 5.0, 5.0, 30.0)),
    // Text in, audio out.
    flat("gpt-4o-mini-tts", rates(0.60, 0.60, 0.60, 12.0)),
];

/// A model id the provider answers with another model.
struct Routed {
    model: &'static str,
    /// The first day (`YYYY-MM-DD`) of the routing.
    since: &'static str,
    target: &'static str,
}

/// Google's retired ids: "billing follows the target model". Before its
/// day an id is not in the price list this table was read from, and so has
/// no price here.
const ROUTED: &[Routed] = &[
    Routed {
        model: "gemini-4-argon",
        since: "2026-12-15",
        target: "gemini-4-carbon",
    },
    Routed {
        model: "gemini-2.5-pro",
        since: "2026-12-01",
        target: "gemini-3.8-flash",
    },
    Routed {
        model: "gemini-2.5-flash",
        since: "2026-12-01",
        target: "gemini-3.5-flash-lite",
    },
];

/// USD per minute of audio, for the models billed by duration instead of
/// by token: file transcription, and live transcription over the realtime
/// socket.
const PER_MINUTE: &[(&str, f64)] = &[
    ("gpt-transcribe", 0.0045),
    ("gpt-4o-mini-transcribe", 0.003),
    ("gpt-4o-transcribe", 0.006),
    ("whisper-1", 0.006),
    ("gpt-live-transcribe", 0.017),
    ("gpt-realtime-whisper", 0.017),
];

/// The embedded prices with the user's `model_prices` laid over them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PriceTable {
    overrides: BTreeMap<String, ModelPrice>,
}

impl PriceTable {
    pub fn new(overrides: &BTreeMap<String, ModelPrice>) -> PriceTable {
        PriceTable {
            overrides: overrides.clone(),
        }
    }

    /// The cost in USD of one call made on `day` (local `YYYY-MM-DD`) to
    /// an endpoint of the given kind, or `None` for a call nobody has a
    /// price for: a model that is not listed, or any model at an endpoint
    /// that is not its vendor's unless `model_prices` names it. A price of
    /// zero in `model_prices` is a price: that is how a local model is
    /// declared free.
    pub fn cost(
        &self,
        model: &str,
        usage: TokenUsage,
        day: &str,
        endpoint: EndpointKind,
    ) -> Option<f64> {
        names_of(model).find_map(|name| self.price_of(name, usage, day, endpoint))
    }

    fn price_of(
        &self,
        model: &str,
        usage: TokenUsage,
        day: &str,
        endpoint: EndpointKind,
    ) -> Option<f64> {
        if let Some(price) = self.overrides.get(model) {
            return Some(Rates::from(*price).cost(usage));
        }
        if !endpoint.is_vendor() {
            return None;
        }
        let model = match ROUTED.iter().find(|routed| routed.model == model) {
            Some(routed) if routed.since <= day => routed.target,
            Some(_) => return None,
            None => model,
        };
        // ISO dates sort as text, and the empty `since` before all of them.
        let listed = TABLE
            .iter()
            .filter(|listed| listed.model == model && listed.since <= day)
            .max_by_key(|listed| listed.since)?;
        // Counts come from providers, custom servers included: one absurd
        // number must not overflow.
        let prompt = usage
            .input
            .saturating_add(usage.cached_input)
            .saturating_add(usage.cache_write);
        let rates = match listed.long_prompt {
            Some((above, long)) if prompt > above => long,
            _ => listed.rates,
        };
        Some(rates.cost(usage))
    }

    /// The cost in USD of `duration` of audio handled by a model that is
    /// billed by the minute, or `None` when no such price is known. Token
    /// prices do not translate into minutes, so the one thing `model_prices`
    /// can say here is that a model is free: an entry whose rates are all
    /// zero, as for a transcription server on this machine that answers to
    /// `whisper-1`. That is also the only price audio has at an endpoint
    /// other than OpenAI's own.
    pub fn audio_cost(
        &self,
        model: &str,
        duration: Duration,
        endpoint: EndpointKind,
    ) -> Option<f64> {
        names_of(model).find_map(|name| {
            let declared_free = self
                .overrides
                .get(name)
                .is_some_and(|price| Rates::from(*price) == rates(0.0, 0.0, 0.0, 0.0));
            if declared_free {
                return Some(0.0);
            }
            if !endpoint.is_vendor() {
                return None;
            }
            PER_MINUTE
                .iter()
                .find(|(listed, _)| *listed == name)
                .map(|(_, per_minute)| duration.as_secs_f64() / 60.0 * per_minute)
        })
    }
}

/// The names a model can be priced under, most specific first: as given, as
/// an id (Gemini's API says `models/<id>`), and as the release a dated
/// snapshot belongs to.
fn names_of(model: &str) -> impl Iterator<Item = &str> {
    let model = model.trim();
    let id = model.strip_prefix("models/").unwrap_or(model);
    [Some(model), Some(id), release_of(id)]
        .into_iter()
        .flatten()
}

/// Whether a model produces images. Their cost is also kept under
/// `image_cost`, the figure 3.x reported separately.
pub fn is_image_model(model: &str) -> bool {
    model.trim().starts_with("gpt-image-")
}

/// The model a dated snapshot belongs to: `gpt-4o` for `gpt-4o-2024-08-06`,
/// `claude-haiku-4-5` for `claude-haiku-4-5-20251001`. Only a date (or
/// `latest`) is removed. A looser prefix match would price a model this
/// table has never heard of (`claude-sonnet-5-6`) as its nearest namesake.
pub fn release_of(model: &str) -> Option<&str> {
    if let Some(release) = model.strip_suffix("-latest") {
        return Some(release);
    }
    let digits = |text: &str, count: usize| {
        text.len() == count && text.bytes().all(|byte| byte.is_ascii_digit())
    };
    let (release, last) = model.rsplit_once('-')?;
    if digits(last, 8) {
        return Some(release);
    }
    let (release, month) = release.rsplit_once('-')?;
    let (release, year) = release.rsplit_once('-')?;
    (digits(year, 4) && digits(month, 2) && digits(last, 2)).then_some(release)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(input: u64, cached_input: u64, cache_write: u64, output: u64) -> TokenUsage {
        TokenUsage {
            input,
            cached_input,
            cache_write,
            output,
        }
    }

    /// A day on which the table is as it was read: [`PRICES_AS_OF`].
    const TODAY: &str = PRICES_AS_OF;

    const VENDOR: EndpointKind = EndpointKind::Vendor;
    const OTHER: EndpointKind = EndpointKind::Other;

    fn close(actual: Option<f64>, expected: f64) {
        let actual = actual.expect("the model has a price");
        assert!(
            (actual - expected).abs() < 1e-9,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn every_token_class_has_its_own_rate() {
        let table = PriceTable::default();
        // 1M of each class on Sonnet 5.5: 2 + 0.10 + 2.50 + 10.
        close(
            table.cost(
                "claude-sonnet-5-5",
                tokens(1_000_000, 1_000_000, 1_000_000, 1_000_000),
                TODAY,
                VENDOR,
            ),
            14.60,
        );
        close(
            table.cost("gpt-6.2-sol", tokens(120_000, 0, 0, 45_000), TODAY, VENDOR),
            0.24 + 0.45,
        );
        close(
            table.cost(
                "gemini-4-hydrogen",
                tokens(10_000, 90_000, 0, 2_000),
                TODAY,
                VENDOR,
            ),
            0.015 + 0.00675 + 0.015,
        );
    }

    #[test]
    fn models_other_than_the_two_3x_knew_are_not_charged_as_gpt_4o_mini() {
        let table = PriceTable::default();
        let usage = tokens(1_000_000, 0, 0, 1_000_000);
        close(table.cost("gpt-4o-mini", usage, TODAY, VENDOR), 0.75);
        close(table.cost("gpt-4o", usage, TODAY, VENDOR), 12.50);
        close(table.cost("claude-fable-5-2", usage, TODAY, VENDOR), 48.0);
        close(table.cost("gemini-4-carbon", usage, TODAY, VENDOR), 24.0);
    }

    #[test]
    fn an_unknown_model_has_no_price() {
        let table = PriceTable::default();
        let usage = tokens(1_000, 0, 0, 1_000);
        assert_eq!(table.cost("llama3.3:70b", usage, TODAY, VENDOR), None);
        assert_eq!(table.cost("", usage, TODAY, VENDOR), None);
        // A namesake is not a price.
        assert_eq!(table.cost("claude-sonnet-5-6", usage, TODAY, VENDOR), None);
        assert_eq!(table.cost("gpt-6.2-sol-turbo", usage, TODAY, VENDOR), None);
        assert_eq!(table.cost("gpt-4o-mini-2024", usage, TODAY, VENDOR), None);
    }

    #[test]
    fn dated_snapshots_and_gemini_resource_names_find_their_model() {
        let table = PriceTable::default();
        let usage = tokens(100_000, 0, 0, 0);
        close(table.cost("gpt-4o-2024-08-06", usage, TODAY, VENDOR), 0.25);
        close(
            table.cost("gpt-4o-mini-2024-07-18", usage, TODAY, VENDOR),
            0.015,
        );
        close(
            table.cost("claude-haiku-4-5-20251001", usage, TODAY, VENDOR),
            0.10,
        );
        close(
            table.cost("models/gemini-4-neon", usage, TODAY, VENDOR),
            0.30,
        );
        close(
            table.cost("gemini-3.8-flash-latest", usage, TODAY, VENDOR),
            0.075,
        );
        close(table.cost(" gpt-6-luna ", usage, TODAY, VENDOR), 0.01);
    }

    #[test]
    fn long_prompts_are_billed_whole_at_the_second_card() {
        let table = PriceTable::default();
        // Haiku 5.5: the prompt length counts cache reads and writes.
        close(
            table.cost(
                "claude-haiku-5-5",
                tokens(100_000, 0, 0, 1_000),
                TODAY,
                VENDOR,
            ),
            0.01 + 0.0005,
        );
        close(
            table.cost(
                "claude-haiku-5-5",
                tokens(60_000, 40_000, 1, 1_000),
                TODAY,
                VENDOR,
            ),
            0.03 + 0.002 + 0.000_000_625 + 0.0025,
        );
        // OpenAI above 272K: input and cache double, output times 1.5.
        close(
            table.cost(
                "gpt-6.2-sol",
                tokens(272_000, 0, 0, 1_000_000),
                TODAY,
                VENDOR,
            ),
            0.544 + 10.0,
        );
        close(
            table.cost(
                "gpt-6.2-sol",
                tokens(272_001, 0, 0, 1_000_000),
                TODAY,
                VENDOR,
            ),
            1.088_004 + 15.0,
        );
        close(
            table.cost(
                "gemini-3.1-pro-preview",
                tokens(200_001, 0, 0, 0),
                TODAY,
                VENDOR,
            ),
            0.800_004,
        );
    }

    #[test]
    fn a_configured_price_wins_and_can_price_an_unknown_model() {
        let mut overrides = BTreeMap::new();
        overrides.insert(
            "gpt-4o".to_string(),
            ModelPrice {
                input: 1.0,
                output: 2.0,
                cached_input: Some(0.5),
                cache_write: None,
            },
        );
        overrides.insert(
            "llama3.3:70b".to_string(),
            ModelPrice {
                input: 0.0,
                output: 0.0,
                cached_input: None,
                cache_write: None,
            },
        );
        let table = PriceTable::new(&overrides);
        let usage = tokens(1_000_000, 1_000_000, 1_000_000, 1_000_000);
        // A class without its own price is billed as input.
        close(
            table.cost("gpt-4o", usage, TODAY, VENDOR),
            1.0 + 0.5 + 1.0 + 2.0,
        );
        // The override also covers the model's dated snapshots.
        close(table.cost("gpt-4o-2024-08-06", usage, TODAY, VENDOR), 4.5);
        // Free is a price, not "unpriced".
        assert_eq!(table.cost("llama3.3:70b", usage, TODAY, VENDOR), Some(0.0));
        close(
            table.cost("gpt-4o-mini", tokens(1_000_000, 0, 0, 0), TODAY, VENDOR),
            0.15,
        );
    }

    #[test]
    fn away_from_the_vendor_only_a_configured_price_prices_a_call() {
        let mut overrides = BTreeMap::new();
        overrides.insert(
            "gpt-4o".to_string(),
            ModelPrice {
                input: 1.0,
                output: 2.0,
                cached_input: None,
                cache_write: None,
            },
        );
        let table = PriceTable::new(&overrides);
        let usage = tokens(1_000_000, 0, 0, 1_000_000);
        // A gateway or a local server that answers to a listed name: what
        // it charges is not the vendor's price.
        for listed in [
            "gpt-6.2-sol",
            "claude-sonnet-5-5",
            "models/gemini-4-neon",
            "gpt-4o-mini-2024-07-18",
        ] {
            assert!(
                table.cost(listed, usage, TODAY, VENDOR).is_some(),
                "{listed}"
            );
            assert_eq!(table.cost(listed, usage, TODAY, OTHER), None, "{listed}");
        }
        assert_eq!(table.cost("llama3.3:70b", usage, TODAY, OTHER), None);
        // What the user priced is priced wherever it is served, dated
        // snapshots included.
        close(table.cost("gpt-4o", usage, TODAY, OTHER), 3.0);
        close(table.cost("gpt-4o-2024-08-06", usage, TODAY, OTHER), 3.0);
    }

    #[test]
    fn image_models_are_recognised_by_family() {
        assert!(is_image_model("gpt-image-2.6-flare"));
        assert!(is_image_model("gpt-image-2"));
        assert!(!is_image_model("gpt-6.2-sol"));
        assert!(!is_image_model("claude-sonnet-5-5"));
        close(
            PriceTable::default().cost(
                "gpt-image-2.6-sunburst",
                tokens(50, 0, 0, 4_000),
                TODAY,
                VENDOR,
            ),
            0.000_25 + 0.12,
        );
    }

    #[test]
    fn the_table_lists_each_card_once_and_is_dated() {
        let is_day = |text: &str| text.parse::<jiff::civil::Date>().is_ok();
        assert!(is_day(PRICES_AS_OF));

        let mut cards: Vec<(&str, &str)> = TABLE
            .iter()
            .map(|listed| (listed.model, listed.since))
            .collect();
        cards.sort_unstable();
        let before = cards.len();
        cards.dedup();
        assert_eq!(cards.len(), before);
        for listed in TABLE {
            assert!(
                listed.since.is_empty() || is_day(listed.since),
                "{}",
                listed.model
            );
            // Every model has a card today; a later one only replaces it.
            assert!(
                TABLE
                    .iter()
                    .any(|first| first.model == listed.model && first.since.is_empty()),
                "{}",
                listed.model
            );
        }
        for routed in ROUTED {
            assert!(is_day(routed.since), "{}", routed.model);
            assert!(TABLE.iter().all(|listed| listed.model != routed.model));
            assert!(TABLE.iter().any(|listed| listed.model == routed.target));
        }
        let mut by_minute: Vec<&str> = PER_MINUTE.iter().map(|(model, _)| *model).collect();
        by_minute.sort_unstable();
        by_minute.dedup();
        assert_eq!(by_minute.len(), PER_MINUTE.len());
    }

    #[test]
    fn a_card_announced_for_a_later_day_applies_from_that_day() {
        let table = PriceTable::default();
        let usage = tokens(1_000_000, 1_000_000, 0, 1_000_000);
        // With the 2027 card alone in the table, the rest of 2026 would be
        // charged, and counted toward the limit, at twice the real price.
        for model in ["gemini-3.8-flash", "gemini-3.6-flash"] {
            close(
                table.cost(model, usage, "2026-12-09", VENDOR),
                0.75 + 0.075 + 3.75,
            );
            close(
                table.cost(model, usage, "2026-12-31", VENDOR),
                0.75 + 0.075 + 3.75,
            );
            close(
                table.cost(model, usage, "2027-01-01", VENDOR),
                1.50 + 0.15 + 7.50,
            );
            close(
                table.cost(model, usage, "2028-03-04", VENDOR),
                1.50 + 0.15 + 7.50,
            );
        }
        // A model without an announced change costs the same on any day.
        close(
            table.cost("gemini-4-neon", usage, "2026-01-01", VENDOR),
            18.15,
        );
        close(
            table.cost("gemini-4-neon", usage, "2027-06-01", VENDOR),
            18.15,
        );
    }

    #[test]
    fn a_routed_id_is_billed_as_its_target_from_the_day_of_the_routing() {
        let table = PriceTable::default();
        let usage = tokens(1_000_000, 0, 0, 1_000_000);
        // Until the 15th the id is a model of its own, with no listed price.
        assert_eq!(
            table.cost("gemini-4-argon", usage, "2026-12-14", VENDOR),
            None
        );
        close(
            table.cost("gemini-4-argon", usage, "2026-12-15", VENDOR),
            24.0,
        );
        close(
            table.cost("models/gemini-4-argon", usage, "2027-02-01", VENDOR),
            24.0,
        );
        // The target's own change of price carries over.
        close(
            table.cost("gemini-2.5-pro", usage, "2026-12-09", VENDOR),
            4.50,
        );
        close(
            table.cost("gemini-2.5-pro", usage, "2027-01-01", VENDOR),
            9.0,
        );
        close(
            table.cost("gemini-2.5-flash", usage, "2026-12-09", VENDOR),
            2.80,
        );

        let mut overrides = BTreeMap::new();
        overrides.insert(
            "gemini-4-argon".to_string(),
            ModelPrice {
                input: 1.0,
                output: 1.0,
                cached_input: None,
                cache_write: None,
            },
        );
        let configured = PriceTable::new(&overrides);
        close(
            configured.cost("gemini-4-argon", usage, "2026-12-14", VENDOR),
            2.0,
        );
        close(
            configured.cost("gemini-4-argon", usage, "2026-12-15", VENDOR),
            2.0,
        );
    }

    #[test]
    fn audio_is_priced_by_the_minute() {
        let table = PriceTable::default();
        let minutes = |count: u64| Duration::from_secs(count * 60);
        close(
            table.audio_cost("gpt-transcribe", minutes(10), VENDOR),
            0.045,
        );
        close(
            table.audio_cost("gpt-live-transcribe", minutes(10), VENDOR),
            0.17,
        );
        close(
            table.audio_cost("whisper-1", Duration::from_secs_f64(12.3), VENDOR),
            0.00123,
        );
        close(
            table.audio_cost("gpt-4o-mini-transcribe-2025-12-15", minutes(1), VENDOR),
            0.003,
        );
        close(
            table.audio_cost("gpt-transcribe", Duration::ZERO, VENDOR),
            0.0,
        );
        // No per-minute price is known for these, and none is invented.
        assert_eq!(
            table.audio_cost("gpt-4o-transcribe-diarize", minutes(1), VENDOR),
            None
        );
        assert_eq!(table.audio_cost("gpt-6.2-sol", minutes(1), VENDOR), None);
        assert_eq!(
            table.audio_cost("faster-whisper-large", minutes(1), VENDOR),
            None
        );
        // Nor do the per-minute models have a price per token.
        assert_eq!(
            table.cost("gpt-transcribe", tokens(1_000, 0, 0, 100), TODAY, VENDOR),
            None
        );
    }

    #[test]
    fn the_default_speech_models_are_priced() {
        let settings = crate::settings::Settings::default();
        let table = PriceTable::default();
        let minute = Duration::from_secs(60);
        for model in [settings.s2t_model(), settings.realtime_model()] {
            assert!(
                table.audio_cost(model, minute, VENDOR).is_some(),
                "{model} has no price per minute"
            );
        }
        assert!(
            table
                .cost(settings.t2s_model(), tokens(1, 0, 0, 1), TODAY, VENDOR)
                .is_some(),
            "{} has no price per token",
            settings.t2s_model()
        );
    }

    #[test]
    fn a_model_declared_free_is_free_by_the_minute_too() {
        let price = |input: f64, output: f64| ModelPrice {
            input,
            output,
            cached_input: None,
            cache_write: None,
        };
        let mut overrides = BTreeMap::new();
        overrides.insert("whisper-1".to_string(), price(0.0, 0.0));
        overrides.insert("faster-whisper-large".to_string(), price(0.0, 0.0));
        overrides.insert("gpt-transcribe".to_string(), price(2.5, 10.0));
        let table = PriceTable::new(&overrides);
        let hour = Duration::from_secs(3_600);
        assert_eq!(table.audio_cost("whisper-1", hour, VENDOR), Some(0.0));
        assert_eq!(
            table.audio_cost("faster-whisper-large", hour, VENDOR),
            Some(0.0)
        );
        // A price per token says nothing about minutes: the listed
        // per-minute price stands.
        close(table.audio_cost("gpt-transcribe", hour, VENDOR), 0.27);

        // On another server the listed price per minute is not its price:
        // free where the user said so, unpriced otherwise.
        assert_eq!(table.audio_cost("whisper-1", hour, OTHER), Some(0.0));
        assert_eq!(table.audio_cost("gpt-transcribe", hour, OTHER), None);
        assert_eq!(
            PriceTable::default().audio_cost("whisper-1", hour, OTHER),
            None
        );
    }

    #[test]
    fn absurd_token_counts_do_not_overflow() {
        let table = PriceTable::default();
        let usage = tokens(u64::MAX, 1, u64::MAX, u64::MAX);
        // Tiered models add the input classes up to choose a card.
        for model in ["gpt-6-luna", "claude-haiku-5-5", "gemini-3.1-pro-preview"] {
            let cost = table
                .cost(model, usage, TODAY, VENDOR)
                .expect("the model is listed");
            assert!(cost.is_finite() && cost > 0.0, "{model}: {cost}");
        }
    }

    #[test]
    fn every_default_model_is_priced() {
        use crate::settings::ProviderKind;
        let table = PriceTable::default();
        for provider in [
            ProviderKind::OpenAi,
            ProviderKind::Anthropic,
            ProviderKind::Gemini,
        ] {
            assert!(
                table
                    .cost(provider.default_model(), tokens(1, 0, 0, 1), TODAY, VENDOR)
                    .is_some(),
                "{} has no price",
                provider.default_model()
            );
        }
    }
}
