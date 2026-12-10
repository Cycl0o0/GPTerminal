use super::*;

fn level(model: &str, effort: Effort) -> Option<&'static str> {
    Model::new(model)
        .thinking(effort)
        .unwrap_or_else(|| panic!("{model} thinks"))
        .level
        .map(Level::as_str)
}

#[test]
fn effort_maps_to_the_levels_each_model_accepts() {
    // Research sheet 5.3 and 6.2, one row per model.
    let rows = [
        ("gemini-4-carbon", ["low", "low", "medium", "high", "high"]),
        ("gemini-4-argon", ["low", "low", "medium", "high", "high"]),
        ("gemini-4-neon", ["low", "low", "medium", "high", "xhigh"]),
        (
            "gemini-4-hydrogen",
            ["low", "low", "medium", "high", "xhigh"],
        ),
        ("gemini-3.8-flash", ["low", "low", "medium", "high", "high"]),
        (
            "gemini-3.6-flash",
            ["minimal", "low", "medium", "high", "high"],
        ),
        (
            "gemini-3.5-flash-lite",
            ["minimal", "low", "medium", "high", "high"],
        ),
        (
            "gemini-3.1-flash-lite",
            ["minimal", "low", "medium", "high", "high"],
        ),
        (
            "gemini-3.1-pro-preview",
            ["low", "low", "medium", "high", "high"],
        ),
        (
            "gemini-3-flash-preview",
            ["minimal", "low", "medium", "high", "high"],
        ),
    ];
    let efforts = [
        Effort::Minimal,
        Effort::Low,
        Effort::Medium,
        Effort::High,
        Effort::Max,
    ];
    for (model, expected) in rows {
        for (effort, expected) in efforts.into_iter().zip(expected) {
            assert_eq!(level(model, effort), Some(expected), "{model} at {effort}");
        }
    }
}

#[test]
fn no_effort_names_no_level_and_no_budget() {
    for model in [
        "gemini-4-hydrogen",
        "gemini-3.6-flash",
        "gemini-2.5-flash-lite",
    ] {
        let thinking = Model::new(model).thinking(Effort::None).unwrap();
        assert_eq!((thinking.level, thinking.budget), (None, None), "{model}");
    }
}

#[test]
fn an_unlisted_current_model_gets_the_levels_every_model_takes() {
    // A model newer than the table, a dated variant of a listed one, and an
    // alias Google points at a current model.
    assert_eq!(level("gemini-4-xenon", Effort::Minimal), Some("low"));
    assert_eq!(level("gemini-5-pro", Effort::Max), Some("high"));
    assert_eq!(level("gemini-flash-latest", Effort::Max), Some("high"));
    assert_eq!(level("gemini-4-hydrogen-001", Effort::Max), Some("xhigh"));
}

#[test]
fn the_models_prefix_does_not_change_what_a_model_is() {
    assert_eq!(
        Model::new("models/gemini-4-hydrogen").thinking(Effort::Max),
        Model::new("gemini-4-hydrogen").thinking(Effort::Max)
    );
    assert_eq!(
        level("models/gemini-4-hydrogen", Effort::Max),
        Some("xhigh")
    );
}

#[test]
fn gemini_2_5_is_given_a_budget_instead_of_a_level() {
    let budgets = [
        (Effort::Minimal, 512),
        (Effort::Low, 1_024),
        (Effort::Medium, 8_192),
        (Effort::High, 24_576),
        (Effort::Max, 24_576),
    ];
    for (effort, budget) in budgets {
        let thinking = Model::new("gemini-2.5-flash-lite")
            .thinking(effort)
            .unwrap();
        assert_eq!(thinking.level, None, "a level is an error before Gemini 3");
        assert_eq!(thinking.budget, Some(budget), "{effort}");
        assert_eq!(thinking.reserve, budget, "{effort}");
    }
}

#[test]
fn a_routed_id_is_asked_what_the_model_serving_it_accepts() {
    // Research sheet 1.4: `gemini-2.5-pro` is answered by `gemini-3.8-flash`
    // and `gemini-2.5-flash` by `gemini-3.5-flash-lite`.
    for (routed, serving) in [
        ("gemini-2.5-pro", "gemini-3.8-flash"),
        ("gemini-2.5-flash", "gemini-3.5-flash-lite"),
        ("models/gemini-2.5-pro", "gemini-3.8-flash"),
    ] {
        let (routed, serving) = (Model::new(routed), Model::new(serving));
        for effort in [
            Effort::None,
            Effort::Minimal,
            Effort::Medium,
            Effort::High,
            Effort::Max,
        ] {
            assert_eq!(routed.thinking(effort), serving.thinking(effort));
        }
        assert!(routed.validates_signatures());
        assert_eq!(routed.takes_temperature(), serving.takes_temperature());
    }

    // A budget is for Gemini 2.5 only, and neither id reaches one any more.
    assert_eq!(level("gemini-2.5-pro", Effort::Minimal), Some("low"));
    assert_eq!(level("gemini-2.5-flash", Effort::Minimal), Some("minimal"));
    let thinking = Model::new("gemini-2.5-pro").thinking(Effort::High).unwrap();
    assert_eq!((thinking.level, thinking.budget), (Some(Level::High), None));
    assert!(!Model::new("gemini-2.5-pro").takes_temperature());
    assert!(Model::new("gemini-2.5-flash").takes_temperature());
}

#[test]
fn only_the_exact_routed_ids_are_routed() {
    for model in [
        "gemini-2.5-flash-lite",
        "gemini-2.5-pro-preview-06-05",
        "gemini-2.5-flash-preview-09-2025",
    ] {
        let thinking = Model::new(model).thinking(Effort::High).unwrap();
        assert_eq!(
            (thinking.level, thinking.budget),
            (None, Some(24_576)),
            "{model}"
        );
        assert!(!Model::new(model).validates_signatures(), "{model}");
    }
}

#[test]
fn a_model_without_thinking_gets_no_thinking_configuration() {
    for model in [
        "gemini-2.0-flash",
        "gemini-1.5-pro",
        "gemma-3-27b-it",
        "tunedModels/my-model-abc",
    ] {
        assert_eq!(Model::new(model).thinking(Effort::High), None, "{model}");
    }
}

#[test]
fn the_reserve_follows_the_level_in_force() {
    let reserve = |model: &str, effort| Model::new(model).thinking(effort).unwrap().reserve;
    // Without an effort the model's own default level decides.
    assert_eq!(reserve("gemini-4-hydrogen", Effort::None), 32_768);
    assert_eq!(reserve("gemini-4-carbon", Effort::None), 16_384);
    assert_eq!(reserve("gemini-3.5-flash-lite", Effort::None), 1_024);
    assert_eq!(reserve("gemini-2.5-flash-lite", Effort::None), 24_576);
    // A clamped level reserves what the clamped level needs.
    assert_eq!(reserve("gemini-4-carbon", Effort::Max), 32_768);
    assert_eq!(reserve("gemini-4-hydrogen", Effort::Max), 65_536);
    assert_eq!(reserve("gemini-4-hydrogen", Effort::Minimal), 4_096);
}

#[test]
fn the_reserve_is_added_past_the_request_limit_only_where_answers_continue() {
    // Gemini 4 continues an answer over several requests.
    assert_eq!(
        Model::new("gemini-4-hydrogen").output_cap(8_192, 65_536),
        73_728
    );
    assert_eq!(
        Model::new("gemini-flash-latest").output_cap(60_000, 32_768),
        92_768
    );
    // Earlier models return at most 65,536 tokens: the reserve stops there.
    assert_eq!(
        Model::new("gemini-3.8-flash").output_cap(8_192, 16_384),
        24_576
    );
    assert_eq!(
        Model::new("gemini-3.8-flash").output_cap(60_000, 16_384),
        65_536
    );
    // What the user asked for is never lowered.
    assert_eq!(
        Model::new("gemini-3.8-flash").output_cap(100_000, 16_384),
        100_000
    );
    assert_eq!(Model::new("gemma-3-27b-it").output_cap(4_000, 0), 4_000);
    assert_eq!(
        Model::new("gemini-4-hydrogen").output_cap(u32::MAX, 65_536),
        u32::MAX
    );
}

#[test]
fn only_generations_before_3_6_still_read_the_temperature() {
    for model in [
        "gemini-2.5-flash-lite",
        "gemini-2.0-flash",
        "gemini-3-flash-preview",
        "gemini-3.1-pro-preview",
        "gemini-3.5-flash-lite",
    ] {
        assert!(Model::new(model).takes_temperature(), "{model}");
    }
    for model in [
        "gemini-3.6-flash",
        "gemini-3.8-flash",
        "gemini-4-hydrogen",
        "gemini-4-carbon",
        "gemini-flash-latest",
        "gemma-3-27b-it",
    ] {
        assert!(!Model::new(model).takes_temperature(), "{model}");
    }
}

#[test]
fn signatures_are_checked_from_gemini_3_on() {
    for model in [
        "gemini-3-flash-preview",
        "gemini-3.8-flash",
        "gemini-4-carbon",
        "gemini-pro-latest",
        // Answered by Gemini 3 models, whatever the ids say.
        "gemini-2.5-pro",
        "gemini-2.5-flash",
    ] {
        assert!(Model::new(model).validates_signatures(), "{model}");
    }
    for model in [
        "gemini-2.5-flash-lite",
        "gemini-2.0-flash",
        "gemma-3-27b-it",
    ] {
        assert!(!Model::new(model).validates_signatures(), "{model}");
    }
}
