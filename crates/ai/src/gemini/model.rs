//! What a Gemini model accepts, read off its id.
//!
//! The API does not say which thinking levels a model takes, whether it
//! still reads `temperature`, or whether it checks thought signatures; the
//! documentation lists that per model. An id the table below does not hold
//! gets what every model of its generation accepts.

use gpterminal_core::settings::Effort;

#[cfg(test)]
mod tests;

/// The most output one request returns on a streaming call, thinking
/// included. A Gemini 4 model goes past it with continuation hops; an
/// earlier model stops there.
const REQUEST_OUTPUT_LIMIT: u32 = 65_536;

/// What a Gemini 2.5 model may spend on thinking when it sets its own
/// budget: the top of the range every model of that series accepts.
const DYNAMIC_BUDGET: u32 = 24_576;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Level {
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
}

impl Level {
    /// The documentation's REST examples send the lower-case form.
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Level::Minimal => "minimal",
            Level::Low => "low",
            Level::Medium => "medium",
            Level::High => "high",
            Level::XHigh => "xhigh",
        }
    }

    /// Output tokens set aside for thinking at this level. The API counts
    /// thinking against `maxOutputTokens` and does not say what a level may
    /// spend, so these are allowances, chosen generous: one that is too
    /// small cuts the answer off before its first word, one that is too
    /// large only lets a long answer run longer.
    fn reserve(self) -> u32 {
        match self {
            Level::Minimal => 1_024,
            Level::Low => 4_096,
            Level::Medium => 16_384,
            Level::High => 32_768,
            Level::XHigh => 65_536,
        }
    }
}

/// The thinking part of a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Thinking {
    /// `thinkingLevel`, for Gemini 3 and later. `None` leaves the model's
    /// default in place.
    pub(super) level: Option<Level>,
    /// `thinkingBudget`, for Gemini 2.5.
    pub(super) budget: Option<u32>,
    /// Output tokens the thinking may take on top of the visible answer.
    pub(super) reserve: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Generation {
    /// `gemini-<major>[.<minor>]-...`
    Numbered(u32, u32),
    /// A Gemini id without a number (`gemini-flash-latest`): a name Google
    /// keeps pointed at a current model.
    Alias,
    /// Not a Gemini id: a Gemma model, a tuned model, a gateway's own name.
    Other,
}

struct LevelRange {
    lowest: Level,
    highest: Level,
    /// What the model uses when the request names no level.
    default: Level,
}

/// The documented models of generation 3 and later, by the start of their
/// id so that dated and preview variants match.
const LEVELS: &[(&str, LevelRange)] = {
    use Level::{High, Low, Medium, Minimal, XHigh};
    &[
        ("gemini-4-carbon", levels(Low, High, Medium)),
        ("gemini-4-argon", levels(Low, High, Medium)),
        ("gemini-4-neon", levels(Low, XHigh, High)),
        ("gemini-4-hydrogen", levels(Low, XHigh, High)),
        ("gemini-3.8-flash", levels(Low, High, Medium)),
        ("gemini-3.6-flash", levels(Minimal, High, Medium)),
        ("gemini-3.5-flash-lite", levels(Minimal, High, Minimal)),
        ("gemini-3.1-flash-lite", levels(Minimal, High, Minimal)),
        ("gemini-3.1-pro-preview", levels(Low, High, High)),
        ("gemini-3-flash-preview", levels(Minimal, High, High)),
    ]
};

/// Every model of generation 3 and later takes `low` to `high`. The default
/// only sizes the reserve, so the largest one is the safe guess.
const COMMON_LEVELS: LevelRange = levels(Level::Low, Level::High, Level::High);

const fn levels(lowest: Level, highest: Level, default: Level) -> LevelRange {
    LevelRange {
        lowest,
        highest,
        default,
    }
}

/// Ids Google answers with another model since 2026-12-01 (its deprecations
/// page). A request under such an id must be one the model behind it takes:
/// a thinking level where the old model took a budget, a signature on a
/// function call the old model did not check. Only these exact ids are
/// routed; `gemini-2.5-flash-lite` is still itself.
const ROUTED: &[(&str, &str)] = &[
    ("gemini-2.5-pro", "gemini-3.8-flash"),
    ("gemini-2.5-flash", "gemini-3.5-flash-lite"),
];

/// Whether a request for the model `id` carries the configured temperature.
pub(crate) fn takes_temperature(id: &str) -> bool {
    Model::new(id).takes_temperature()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Model<'a> {
    /// The model that answers, without the `models/` prefix. The request
    /// itself still goes to the id the user configured.
    id: &'a str,
    generation: Generation,
}

impl<'a> Model<'a> {
    pub(super) fn new(id: &'a str) -> Model<'a> {
        let id = id.strip_prefix("models/").unwrap_or(id);
        let id = ROUTED
            .iter()
            .find(|(routed, _)| *routed == id)
            .map_or(id, |(_, serving)| serving);
        let generation = match id.strip_prefix("gemini-") {
            None => Generation::Other,
            Some(rest) => {
                let number = rest.split('-').next().unwrap_or(rest);
                let (major, minor) = number.split_once('.').unwrap_or((number, "0"));
                match (major.parse(), minor.parse()) {
                    (Ok(major), Ok(minor)) => Generation::Numbered(major, minor),
                    _ => Generation::Alias,
                }
            }
        };
        Model { id, generation }
    }

    /// How `effort` is asked of this model, or `None` for a model that has
    /// no thinking to control: sending it a thinking configuration is an
    /// error.
    pub(super) fn thinking(self, effort: Effort) -> Option<Thinking> {
        match self.generation {
            Generation::Numbered(2, 5) => {
                let budget = budget_for(effort);
                Some(Thinking {
                    level: None,
                    budget,
                    reserve: budget.unwrap_or(DYNAMIC_BUDGET),
                })
            }
            Generation::Numbered(major, _) if major < 3 => None,
            Generation::Other => None,
            Generation::Numbered(..) | Generation::Alias => {
                let range = self.level_range();
                let level = level_for(effort).map(|level| level.clamp(range.lowest, range.highest));
                Some(Thinking {
                    level,
                    budget: None,
                    reserve: level.unwrap_or(range.default).reserve(),
                })
            }
        }
    }

    fn level_range(self) -> &'static LevelRange {
        LEVELS
            .iter()
            .find(|(prefix, _)| self.id.starts_with(prefix))
            .map_or(&COMMON_LEVELS, |(_, range)| range)
    }

    /// `maxOutputTokens` for an answer of `visible` tokens whose thinking
    /// may take `reserve` more. Before Gemini 4 the reserve is added only up
    /// to what one request can return; a larger value the user chose
    /// themselves is sent as it is.
    pub(super) fn output_cap(self, visible: u32, reserve: u32) -> u32 {
        let wanted = visible.saturating_add(reserve);
        if self.continues_long_output() {
            wanted
        } else {
            wanted.min(REQUEST_OUTPUT_LIMIT).max(visible)
        }
    }

    /// Gemini 4 answers a cap above the per-request limit with continuation
    /// hops.
    fn continues_long_output(self) -> bool {
        match self.generation {
            Generation::Numbered(major, _) => major >= 4,
            Generation::Alias => true,
            Generation::Other => false,
        }
    }

    /// Gemini 3.6 Flash and everything newer ignore the sampling parameters
    /// today and are announced to reject them. Only an id that names an
    /// older generation is known to still read `temperature`.
    pub(super) fn takes_temperature(self) -> bool {
        matches!(self.generation, Generation::Numbered(major, minor) if (major, minor) < (3, 6))
    }

    /// From Gemini 3 on, a function call that comes back without its thought
    /// signature is a validation error.
    pub(super) fn validates_signatures(self) -> bool {
        match self.generation {
            Generation::Numbered(major, _) => major >= 3,
            Generation::Alias => true,
            Generation::Other => false,
        }
    }
}

fn level_for(effort: Effort) -> Option<Level> {
    match effort {
        Effort::None => None,
        Effort::Minimal => Some(Level::Minimal),
        Effort::Low => Some(Level::Low),
        Effort::Medium => Some(Level::Medium),
        Effort::High => Some(Level::High),
        Effort::Max => Some(Level::XHigh),
    }
}

/// Budgets inside the range all three Gemini 2.5 models accept (512 to
/// 24,576), so none of them is rejected and none switches thinking off.
fn budget_for(effort: Effort) -> Option<u32> {
    match effort {
        Effort::None => None,
        Effort::Minimal => Some(512),
        Effort::Low => Some(1_024),
        Effort::Medium => Some(8_192),
        Effort::High | Effort::Max => Some(DYNAMIC_BUDGET),
    }
}
