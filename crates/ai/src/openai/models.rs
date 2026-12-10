//! What each OpenAI model family accepts, as its model page stated on
//! 2026-12-09. Requests to OpenAI's own endpoint are shaped by this table,
//! and so are requests for one of its reasoning models wherever that model
//! is served; any other model of a compatible server is sent what the user
//! configured.

use gpterminal_core::settings::Effort;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Family {
    pub reasoning: Reasoning,
    /// The wire value of the highest effort the family lists.
    pub top_effort: &'static str,
    pub chat_tools: ChatTools,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reasoning {
    /// The GPT-4 generation: no effort parameter, sampling parameters work.
    Never,
    /// Off unless an effort is sent (GPT-5.4, GPT-5.2).
    OnRequest,
    /// On unless `none` is sent, which this client only does where Chat
    /// Completions demands it for tools.
    Always,
}

/// Function tools over Chat Completions. The Responses API has no such
/// restriction, which is why it is the default for OpenAI's endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ChatTools {
    Yes,
    /// Only with `reasoning_effort: "none"`.
    WithoutReasoning,
    No,
}

/// Longest prefix first. Dated snapshots (`gpt-5.4-2026-03-05`) match the
/// row of their model.
const FAMILIES: [(&str, Family); 13] = [
    // The gpt-6.2 pages print no effort list and say only that `none` is
    // rejected; every other GPT-6 page lists `max`.
    ("gpt-6.2", family(Reasoning::Always, "max", ChatTools::No)),
    ("gpt-6.1", family(Reasoning::Always, "max", ChatTools::No)),
    (
        "gpt-6-astra",
        family(Reasoning::Always, "max", ChatTools::No),
    ),
    (
        "gpt-6",
        family(Reasoning::Always, "max", ChatTools::WithoutReasoning),
    ),
    (
        "gpt-5.6",
        family(Reasoning::Always, "max", ChatTools::WithoutReasoning),
    ),
    (
        "gpt-5.5",
        family(Reasoning::Always, "xhigh", ChatTools::WithoutReasoning),
    ),
    (
        "gpt-5.4",
        family(Reasoning::OnRequest, "xhigh", ChatTools::WithoutReasoning),
    ),
    (
        "gpt-5.2",
        family(Reasoning::OnRequest, "xhigh", ChatTools::Yes),
    ),
    // The first reasoning models. Their pages were not read; these rows
    // hold what 3.x knew of the ids: `max_completion_tokens`, no
    // temperature, efforts up to `high`.
    ("gpt-5", family(Reasoning::Always, "high", ChatTools::Yes)),
    ("gpt-4", family(Reasoning::Never, "high", ChatTools::Yes)),
    ("o1", family(Reasoning::Always, "high", ChatTools::Yes)),
    ("o3", family(Reasoning::Always, "high", ChatTools::Yes)),
    ("o4", family(Reasoning::Always, "high", ChatTools::Yes)),
];

/// A model of OpenAI's own endpoint that this table does not know is taken
/// for a reasoning model, as every model OpenAI released since GPT-5 is, and
/// is sent only what all of them accept: no sampling parameters, and `high`
/// as the highest effort.
const UNLISTED: Family = family(Reasoning::Always, "high", ChatTools::Yes);

const fn family(reasoning: Reasoning, top_effort: &'static str, chat_tools: ChatTools) -> Family {
    Family {
        reasoning,
        top_effort,
        chat_tools,
    }
}

/// Whether a request for `model` at `effort` carries the configured
/// temperature. A model that reasons rejects one. A model on another server
/// that this table does not know is sent it: that is where the setting is
/// for.
pub(crate) fn takes_temperature(vendor: bool, model: &str, effort: Effort) -> bool {
    Family::on(vendor, model).is_none_or(|family| !family.reasons(effort))
}

impl Family {
    /// What is known of `model` on a server: its family on OpenAI's own
    /// endpoint (`vendor`), and elsewhere only that of a reasoning model.
    pub(super) fn on(vendor: bool, model: &str) -> Option<Family> {
        if vendor {
            Some(Family::of(model))
        } else {
            Family::of_reasoning_model(model)
        }
    }

    /// The family of a model on OpenAI's own endpoint.
    fn of(model: &str) -> Family {
        Family::listed(model).unwrap_or(UNLISTED)
    }

    /// The family of `model` when its id is that of an OpenAI reasoning
    /// model. Behind a gateway (Azure, a proxy) such a model is still the
    /// same model: it rejects `max_tokens` and a temperature, and its
    /// output cap counts hidden reasoning. Every other id on another server
    /// names a model this table knows nothing about.
    fn of_reasoning_model(model: &str) -> Option<Family> {
        Family::listed(model).filter(|family| family.reasoning != Reasoning::Never)
    }

    fn listed(model: &str) -> Option<Family> {
        // A fine-tune is named `ft:<base model>:<organisation>:...`.
        let base = model.strip_prefix("ft:").unwrap_or(model);
        FAMILIES
            .iter()
            .find(|(prefix, _)| base.starts_with(prefix))
            .map(|(_, family)| *family)
    }

    /// The `reasoning.effort` value for `effort`; `None` sends nothing and
    /// leaves the model its default. No current model lists `minimal`; the
    /// guide says to send `low` in its place.
    pub(super) fn effort(self, effort: Effort) -> Option<&'static str> {
        if self.reasoning == Reasoning::Never {
            return None;
        }
        match effort {
            Effort::None => None,
            Effort::Minimal | Effort::Low => Some("low"),
            Effort::Medium => Some("medium"),
            Effort::High => Some("high"),
            Effort::Max => Some(self.top_effort),
        }
    }

    /// Whether a request with this effort makes the model reason. A model
    /// that reasons rejects `temperature`, and its hidden reasoning counts
    /// against the output cap.
    pub(super) fn reasons(self, effort: Effort) -> bool {
        match self.reasoning {
            Reasoning::Never => false,
            Reasoning::OnRequest => effort != Effort::None,
            Reasoning::Always => true,
        }
    }

    /// The output cap to send for a visible-output budget of `max_tokens`.
    pub(super) fn output_cap(self, max_tokens: u32, effort: Effort) -> u32 {
        if self.reasons(effort) {
            max_tokens.saturating_add(reasoning_reserve(effort))
        } else {
            max_tokens
        }
    }
}

/// OpenAI's cap covers hidden reasoning as well as the answer, and a turn
/// that spends the cap on reasoning ends without any text. The reasoning
/// guide says to reserve at least 25,000 tokens for it; the higher efforts
/// think longer, so their reserve is larger.
fn reasoning_reserve(effort: Effort) -> u32 {
    match effort {
        Effort::High => 50_000,
        Effort::Max => 100_000,
        Effort::None | Effort::Minimal | Effort::Low | Effort::Medium => 25_000,
    }
}

/// The effort value for a compatible server, whose model is unknown: the
/// three values every implementation of the parameter has.
pub(super) fn compatible_effort(effort: Effort) -> Option<&'static str> {
    match effort {
        Effort::None => None,
        Effort::Minimal | Effort::Low => Some("low"),
        Effort::Medium => Some("medium"),
        Effort::High | Effort::Max => Some("high"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_documented_model_gets_the_row_of_its_page() {
        let rows = [
            ("gpt-6.2-astra", Reasoning::Always, "max", ChatTools::No),
            ("gpt-6.2-sol", Reasoning::Always, "max", ChatTools::No),
            ("gpt-6.1-terra", Reasoning::Always, "max", ChatTools::No),
            ("gpt-6.1-sol", Reasoning::Always, "max", ChatTools::No),
            ("gpt-6-astra", Reasoning::Always, "max", ChatTools::No),
            (
                "gpt-6-luna",
                Reasoning::Always,
                "max",
                ChatTools::WithoutReasoning,
            ),
            (
                "gpt-6-sol",
                Reasoning::Always,
                "max",
                ChatTools::WithoutReasoning,
            ),
            (
                "gpt-5.6-terra",
                Reasoning::Always,
                "max",
                ChatTools::WithoutReasoning,
            ),
            (
                "gpt-5.5",
                Reasoning::Always,
                "xhigh",
                ChatTools::WithoutReasoning,
            ),
            (
                "gpt-5.4-mini",
                Reasoning::OnRequest,
                "xhigh",
                ChatTools::WithoutReasoning,
            ),
            (
                "gpt-5.4-2026-03-05",
                Reasoning::OnRequest,
                "xhigh",
                ChatTools::WithoutReasoning,
            ),
            ("gpt-5.2", Reasoning::OnRequest, "xhigh", ChatTools::Yes),
            ("gpt-4o-mini", Reasoning::Never, "high", ChatTools::Yes),
            ("gpt-4.1", Reasoning::Never, "high", ChatTools::Yes),
            (
                "ft:gpt-4o-mini:acme::abc123",
                Reasoning::Never,
                "high",
                ChatTools::Yes,
            ),
            ("gpt-5-mini", Reasoning::Always, "high", ChatTools::Yes),
            ("o3", Reasoning::Always, "high", ChatTools::Yes),
            ("o4-mini", Reasoning::Always, "high", ChatTools::Yes),
            ("gpt-7-nova", Reasoning::Always, "high", ChatTools::Yes),
        ];
        for (model, reasoning, top_effort, chat_tools) in rows {
            assert_eq!(
                Family::of(model),
                family(reasoning, top_effort, chat_tools),
                "{model}"
            );
        }
    }

    #[test]
    fn only_ids_of_openai_reasoning_models_are_recognised_on_another_server() {
        for model in [
            "o1",
            "o3-mini",
            "o4-mini",
            "gpt-5",
            "gpt-5.2",
            "gpt-6.2-sol",
            "ft:gpt-5.4:acme::abc123",
        ] {
            assert_eq!(
                Family::of_reasoning_model(model),
                Some(Family::of(model)),
                "{model}"
            );
        }
        for model in [
            "gpt-4o-mini",
            "gpt-7-nova",
            "llama3.2",
            "qwen3:8b",
            "openai/o3",
            "olmo-2",
        ] {
            assert_eq!(Family::of_reasoning_model(model), None, "{model}");
        }
    }

    #[test]
    fn effort_maps_to_what_the_family_lists() {
        let sol = Family::of("gpt-6.2-sol");
        assert_eq!(sol.effort(Effort::None), None);
        assert_eq!(sol.effort(Effort::Minimal), Some("low"));
        assert_eq!(sol.effort(Effort::Low), Some("low"));
        assert_eq!(sol.effort(Effort::Medium), Some("medium"));
        assert_eq!(sol.effort(Effort::High), Some("high"));
        assert_eq!(sol.effort(Effort::Max), Some("max"));
        assert_eq!(Family::of("gpt-5.5").effort(Effort::Max), Some("xhigh"));
        assert_eq!(Family::of("gpt-5.2").effort(Effort::Max), Some("xhigh"));
        for effort in Effort::ALL {
            assert_eq!(Family::of("gpt-4o-mini").effort(*effort), None);
        }
    }

    #[test]
    fn a_compatible_server_gets_only_the_three_common_values() {
        let sent: Vec<_> = Effort::ALL
            .iter()
            .map(|effort| compatible_effort(*effort))
            .collect();
        assert_eq!(
            sent,
            [
                None,
                Some("low"),
                Some("low"),
                Some("medium"),
                Some("high"),
                Some("high")
            ]
        );
    }

    #[test]
    fn the_output_cap_leaves_room_for_reasoning_only_where_there_is_any() {
        let sol = Family::of("gpt-6.2-sol");
        assert_eq!(sol.output_cap(4_000, Effort::None), 29_000);
        assert_eq!(sol.output_cap(4_000, Effort::Low), 29_000);
        assert_eq!(sol.output_cap(4_000, Effort::High), 54_000);
        assert_eq!(sol.output_cap(4_000, Effort::Max), 104_000);
        assert_eq!(sol.output_cap(u32::MAX, Effort::Max), u32::MAX);

        // Reasoning is off by default on GPT-5.4 and absent on GPT-4.
        let quiet = Family::of("gpt-5.4");
        assert_eq!(quiet.output_cap(4_000, Effort::None), 4_000);
        assert_eq!(quiet.output_cap(4_000, Effort::Medium), 29_000);
        assert_eq!(
            Family::of("gpt-4o-mini").output_cap(4_000, Effort::Max),
            4_000
        );
    }
}
