//! What each Claude model accepts.
//!
//! The Messages API answers 400 to a setting the named model does not have,
//! so the request is shaped per model before it is sent. The table follows
//! the model generations as documented on 2026-11-03: which models think
//! without being asked, which take an effort level, and how much they can
//! write.
//!
//! An id this table does not know is treated as a current-generation model.
//! New models have so far kept the request surface of the generation before
//! them, and a wrong guess for a foreign id costs one clear 400. Ids of
//! retired generations are still read: gateways keep serving those models
//! after Anthropic has stopped.

use gpterminal_core::settings::Effort;

#[cfg(test)]
mod tests;

/// The `max_tokens` sent when the user set no limit: the documented starting
/// point for streamed requests, and within every model's ceiling.
const DEFAULT_MAX_TOKENS: u32 = 64_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ModelProfile {
    thinking: Thinking,
    effort: EffortLevels,
    /// The largest `max_tokens` the model takes.
    max_output: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Thinking {
    /// Adaptive thinking runs unless the request says otherwise, and on the
    /// newest models cannot be turned off at all.
    OnByDefault,
    /// Adaptive thinking exists, but a request without the field runs
    /// without thinking (Opus 4.6 to 4.8, Sonnet 4.6).
    OptIn,
    /// Thinking takes a fixed token budget, which this client never sets.
    BudgetOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EffortLevels {
    /// `low`, `medium`, `high` and `max`.
    UpToMax,
    /// `low`, `medium` and `high` (Opus 4.5).
    UpToHigh,
    /// `output_config.effort` is an error.
    None,
}

const CURRENT: ModelProfile = ModelProfile {
    thinking: Thinking::OnByDefault,
    effort: EffortLevels::UpToMax,
    max_output: 128_000,
};

const OPT_IN_THINKING: ModelProfile = ModelProfile {
    thinking: Thinking::OptIn,
    effort: EffortLevels::UpToMax,
    max_output: 128_000,
};

const OPUS_4_5: ModelProfile = ModelProfile {
    thinking: Thinking::BudgetOnly,
    effort: EffortLevels::UpToHigh,
    max_output: 64_000,
};

const LEGACY: ModelProfile = ModelProfile {
    thinking: Thinking::BudgetOnly,
    effort: EffortLevels::None,
    max_output: 64_000,
};

/// The request surface of [`LEGACY`], for the models that write less.
const fn legacy_writing(max_output: u32) -> ModelProfile {
    ModelProfile {
        max_output,
        ..LEGACY
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Line {
    Fable,
    Mythos,
    Opus,
    Sonnet,
    Haiku,
}

impl ModelProfile {
    pub(super) fn of(model: &str) -> ModelProfile {
        let Some((line, version)) = parse(model) else {
            return CURRENT;
        };
        match line {
            Line::Fable | Line::Mythos => CURRENT,
            _ if version >= (5, 0) => CURRENT,
            Line::Opus | Line::Sonnet if version >= (4, 6) => OPT_IN_THINKING,
            Line::Opus if version == (4, 5) => OPUS_4_5,
            Line::Opus if version >= (4, 0) => legacy_writing(32_000),
            _ if version >= (3, 7) => LEGACY,
            _ if version >= (3, 5) => legacy_writing(8_192),
            _ => legacy_writing(4_096),
        }
    }

    /// Whether the request asks for adaptive thinking. Where thinking runs
    /// by default the field is still sent, because only it can ask for the
    /// summaries the interface shows. Where thinking is opt-in, an effort
    /// level is the user's request for it.
    pub(super) fn sends_thinking(self, effort: Effort) -> bool {
        match self.thinking {
            Thinking::OnByDefault => true,
            Thinking::OptIn => effort != Effort::None,
            Thinking::BudgetOnly => false,
        }
    }

    /// The `output_config.effort` value for the configured effort, if the
    /// model takes one.
    pub(super) fn effort(self, effort: Effort) -> Option<&'static str> {
        let level = match effort {
            Effort::None => return None,
            Effort::Minimal | Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::Max => "max",
        };
        match self.effort {
            EffortLevels::UpToMax => Some(level),
            EffortLevels::UpToHigh if level == "max" => Some("high"),
            EffortLevels::UpToHigh => Some(level),
            EffortLevels::None => None,
        }
    }

    /// The `max_tokens` to send for a budget of `visible` output tokens.
    ///
    /// The API's cap also counts thinking, so a request that thinks gets
    /// room for it on top: a cap sized for the answer alone would be used
    /// up before the first visible word.
    pub(super) fn max_tokens(self, visible: Option<u32>, effort: Effort) -> u32 {
        let Some(visible) = visible else {
            return DEFAULT_MAX_TOKENS.min(self.max_output);
        };
        let headroom = if self.sends_thinking(effort) {
            thinking_headroom(effort)
        } else {
            0
        };
        visible.saturating_add(headroom).min(self.max_output)
    }
}

/// How many tokens to set aside for thinking. Thinking grows with effort;
/// `none` leaves the model at its own default, which is `high` on most
/// models.
fn thinking_headroom(effort: Effort) -> u32 {
    match effort {
        Effort::Minimal | Effort::Low => 8_000,
        Effort::Medium => 16_000,
        Effort::None | Effort::High => 32_000,
        Effort::Max => 64_000,
    }
}

/// Reads the line and version out of a model id, in either order Anthropic
/// has used: `claude-sonnet-5-5` and `claude-haiku-4-5-20251001` since
/// Claude 4, `claude-3-5-sonnet-20241022` before it. Gateways spell the same
/// models with a prefix, a suffix or a dotted version
/// (`anthropic/claude-opus-4.8`, `us.anthropic.claude-opus-4-8-v1:0`,
/// `claude-haiku-4-5@20251001`, `claude-3.7-sonnet:thinking`).
///
/// An id without a version (`claude-sonnet-latest`) is not read: it names
/// whatever is newest.
fn parse(model: &str) -> Option<(Line, (u32, u32))> {
    let model = model.to_ascii_lowercase();
    let name = &model[model.rfind("claude-")? + "claude-".len()..];
    let mut segments = name.split('-').peekable();
    if let Some(line) = segments.peek().copied().and_then(line) {
        segments.next();
        return Some((line, version(&mut segments)?));
    }
    let version = version(&mut segments)?;
    Some((segments.next().and_then(line)?, version))
}

/// The line a segment names, whatever follows the name
/// (`sonnet@20250219`, `sonnet:thinking`).
fn line(segment: &str) -> Option<Line> {
    let name = segment
        .find(|c: char| !c.is_ascii_alphabetic())
        .map_or(segment, |end| &segment[..end]);
    match name {
        "fable" => Some(Line::Fable),
        "mythos" => Some(Line::Mythos),
        "opus" => Some(Line::Opus),
        "sonnet" => Some(Line::Sonnet),
        "haiku" => Some(Line::Haiku),
        _ => None,
    }
}

/// Takes a version off the front of `segments`: `4-8`, `4.8`, or `4` alone,
/// whose minor version is 0.
fn version<'a>(
    segments: &mut std::iter::Peekable<impl Iterator<Item = &'a str>>,
) -> Option<(u32, u32)> {
    let first = segments.next()?;
    if let Some((major, minor)) = first.split_once('.') {
        return Some((version_number(major)?, version_number(minor)?));
    }
    let major = version_number(first)?;
    let minor = segments.peek().copied().and_then(version_number);
    if minor.is_some() {
        segments.next();
    }
    Some((major, minor.unwrap_or(0)))
}

/// A version number is one or two digits. Longer runs are release dates
/// (`20251001`), and a suffix after the digits (`5@20251001`, `8:0`) is not
/// part of the number.
fn version_number(segment: &str) -> Option<u32> {
    let digits = segment
        .find(|c: char| !c.is_ascii_digit())
        .map_or(segment, |end| &segment[..end]);
    if (1..=2).contains(&digits.len()) {
        digits.parse().ok()
    } else {
        None
    }
}
