use super::*;

/// What the request carries for a model at a given effort: whether the
/// thinking field is sent, the effort value, and the cap for an unset and
/// for an 8,192-token visible budget.
fn shape(model: &str, effort: Effort) -> (bool, Option<&'static str>, u32, u32) {
    let profile = ModelProfile::of(model);
    (
        profile.sends_thinking(effort),
        profile.effort(effort),
        profile.max_tokens(None, effort),
        profile.max_tokens(Some(8_192), effort),
    )
}

#[test]
fn models_that_think_by_default_always_ask_for_adaptive_thinking() {
    for model in [
        "claude-fable-5-2",
        "claude-fable-5-1",
        "claude-fable-5",
        "claude-mythos-5-2",
        "claude-opus-5-5",
        "claude-opus-5",
        "claude-sonnet-5-5",
        "claude-sonnet-5",
        "claude-haiku-5-5",
    ] {
        assert_eq!(
            shape(model, Effort::None),
            (true, None, 64_000, 40_192),
            "{model}"
        );
        assert_eq!(
            shape(model, Effort::Max),
            (true, Some("max"), 64_000, 72_192),
            "{model}"
        );
    }
}

#[test]
fn opt_in_models_think_only_when_an_effort_is_set() {
    for model in [
        "claude-opus-4-8",
        "claude-opus-4-7",
        "claude-opus-4-6",
        "claude-sonnet-4-6",
    ] {
        assert_eq!(
            shape(model, Effort::None),
            (false, None, 64_000, 8_192),
            "{model}"
        );
        assert_eq!(
            shape(model, Effort::Medium),
            (true, Some("medium"), 64_000, 24_192),
            "{model}"
        );
    }
}

#[test]
fn haiku_4_5_gets_neither_thinking_nor_effort() {
    for effort in [Effort::None, Effort::Low, Effort::Max] {
        assert_eq!(
            shape("claude-haiku-4-5", effort),
            (false, None, 64_000, 8_192),
            "{effort}"
        );
    }
}

#[test]
fn opus_4_5_takes_effort_up_to_high_and_no_adaptive_thinking() {
    assert_eq!(
        shape("claude-opus-4-5", Effort::Max),
        (false, Some("high"), 64_000, 8_192)
    );
    assert_eq!(
        shape("claude-opus-4-5", Effort::Minimal),
        (false, Some("low"), 64_000, 8_192)
    );
}

#[test]
fn every_effort_level_maps_to_a_documented_value() {
    let profile = ModelProfile::of("claude-sonnet-5-5");
    let mapped: Vec<_> = Effort::ALL.iter().map(|e| profile.effort(*e)).collect();
    assert_eq!(
        mapped,
        [
            None,
            Some("low"),
            Some("low"),
            Some("medium"),
            Some("high"),
            Some("max")
        ]
    );
}

#[test]
fn the_cap_never_exceeds_what_the_model_can_write() {
    let current = ModelProfile::of("claude-opus-5-5");
    assert_eq!(current.max_tokens(Some(120_000), Effort::High), 128_000);
    assert_eq!(current.max_tokens(Some(u32::MAX), Effort::Max), 128_000);
    let haiku = ModelProfile::of("claude-haiku-4-5");
    assert_eq!(haiku.max_tokens(Some(100_000), Effort::None), 64_000);
}

#[test]
fn thinking_headroom_grows_with_effort() {
    let profile = ModelProfile::of("claude-sonnet-5-5");
    let caps: Vec<_> = Effort::ALL
        .iter()
        .map(|effort| profile.max_tokens(Some(1_000), *effort))
        .collect();
    assert_eq!(caps, [33_000, 9_000, 9_000, 17_000, 33_000, 65_000]);
}

#[test]
fn gateway_spellings_and_dated_ids_name_the_same_model() {
    for (spelling, canonical) in [
        ("claude-haiku-4-5-20251001", "claude-haiku-4-5"),
        ("claude-haiku-4-5@20251001", "claude-haiku-4-5"),
        ("anthropic/claude-haiku-4-5", "claude-haiku-4-5"),
        ("us.anthropic.claude-opus-4-8-v1:0", "claude-opus-4-8"),
        ("anthropic.claude-sonnet-5-5", "claude-sonnet-5-5"),
        ("Claude-Opus-4-5-20251101", "claude-opus-4-5"),
        ("claude-sonnet-4-5-20250929", "claude-haiku-4-5"),
        ("claude-sonnet-4-20250514", "claude-haiku-4-5"),
        ("anthropic/claude-opus-4.8", "claude-opus-4-8"),
        ("claude-opus-4.8:beta", "claude-opus-4-8"),
        ("claude-sonnet-4.6", "claude-sonnet-4-6"),
        ("anthropic/claude-sonnet-5.5", "claude-sonnet-5-5"),
        ("claude-opus-4.5", "claude-opus-4-5"),
        ("claude-4.5-opus", "claude-opus-4-5"),
        ("claude-4-sonnet", "claude-sonnet-4-5"),
        ("claude-3.7-sonnet:thinking", "claude-3-7-sonnet-20250219"),
        (
            "anthropic.claude-3-5-sonnet-20241022-v2:0",
            "claude-3-5-sonnet-20241022",
        ),
        ("claude-3-5-haiku@20241022", "claude-3-5-haiku-20241022"),
    ] {
        assert_eq!(
            ModelProfile::of(spelling),
            ModelProfile::of(canonical),
            "{spelling}"
        );
    }
}

#[test]
fn a_dotted_version_keeps_the_effort_the_user_set() {
    for model in ["anthropic/claude-opus-4.8", "claude-sonnet-4.6"] {
        assert_eq!(
            shape(model, Effort::High),
            (true, Some("high"), 64_000, 40_192),
            "{model}"
        );
    }
}

#[test]
fn models_before_claude_4_get_neither_thinking_nor_effort_and_their_own_cap() {
    for (model, cap) in [
        ("claude-3-7-sonnet-20250219", 64_000),
        ("anthropic.claude-3-7-sonnet-20250219-v1:0", 64_000),
        ("claude-3-5-sonnet-20241022", 8_192),
        ("claude-3-5-haiku-20241022", 8_192),
        ("claude-3.5-sonnet", 8_192),
        ("claude-3-opus-20240229", 4_096),
        ("claude-3-haiku-20240307", 4_096),
    ] {
        for effort in [Effort::None, Effort::High] {
            assert_eq!(
                shape(model, effort),
                (false, None, cap, cap.min(8_192)),
                "{model} at {effort}"
            );
        }
    }
}

#[test]
fn the_first_opus_4_models_write_half_of_what_their_successors_do() {
    for model in ["claude-opus-4-20250514", "claude-opus-4-1-20250805"] {
        assert_eq!(
            shape(model, Effort::High),
            (false, None, 32_000, 8_192),
            "{model}"
        );
    }
    let opus_4_1 = ModelProfile::of("claude-opus-4-1");
    assert_eq!(opus_4_1.max_tokens(Some(50_000), Effort::None), 32_000);
}

#[test]
fn ids_the_table_does_not_know_are_treated_as_current_models() {
    for model in [
        "claude-opus-6",
        "claude-sonnet-7-1",
        "claude-haiku-6",
        "claude-nova-1",
        "claude-mythos-preview",
        "claude-sonnet-latest",
        "claude-opus",
        "claude-instant-1.2",
        "claude-2.1",
        "my-gateway-alias",
        "",
    ] {
        assert_eq!(ModelProfile::of(model), CURRENT, "{model}");
    }
}
