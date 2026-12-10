use super::*;

#[test]
fn the_hint_for_an_unknown_model_names_the_closest_and_counts_what_it_leaves_out() {
    let models: Vec<String> = (0..MODELS_NAMED + 5)
        .map(|index| format!("model-{index:02}"))
        .collect();

    let hint = models_hint("model-0x", &models);

    assert!(
        hint.starts_with("did you mean model-00? the provider has: model-00, model-01, "),
        "{hint}"
    );
    assert!(
        hint.ends_with("model-39 and 5 more (`gpterminal config models` lists them all)"),
        "{hint}"
    );
    assert_eq!(
        models_hint("nothing-like-it", &models[..2]),
        "the provider has: model-00, model-01"
    );
}

#[test]
fn help_lists_each_command_once_with_the_names_kept_from_3x() {
    let capture = gpterminal_ui::Capture::plain();
    capture.term().out().show(&help()).unwrap();
    let shown = capture.out();

    let rows: Vec<&str> = shown.lines().skip(1).collect();
    assert_eq!(rows.len(), CATALOG.len(), "{shown}");
    assert!(
        rows.iter()
            .any(|row| row.starts_with("/undo, /revert ") && row.ends_with("last wrote")),
        "{shown}"
    );
    assert!(
        rows.iter().any(|row| row.starts_with("/quit, /exit, /q ")),
        "{shown}"
    );
}
