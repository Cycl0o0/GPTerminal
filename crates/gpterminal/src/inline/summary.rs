//! The dim line that closes a turn:
//! `claude-sonnet-5-5 · 2.1k in · 380 out · $0.0123 · 4.2s`.

use std::time::Duration;

use gpterminal_agent::events::TurnReport;
use gpterminal_ui::{layout, units};

/// The closing line of a turn that took `took`, in at most `width`
/// columns: the fields that do not fit are dropped from the right. `None`
/// for a turn that called no model. The tokens are left out when no call
/// reported any, the price when a call has none: a sum over only some of
/// the calls would read as the whole.
pub(super) fn line(
    model: &str,
    report: &TurnReport,
    took: Duration,
    separator: &str,
    width: usize,
) -> Option<String> {
    if report.rounds == 0 {
        return None;
    }
    let mut parts = vec![model.to_owned()];
    let used = &report.usage;
    if used.calls > 0 {
        parts.push(format!("{} in", units::tokens(used.usage.prompt_tokens())));
        parts.push(format!("{} out", units::tokens(used.usage.output)));
        if used.unpriced_calls == 0 {
            parts.push(units::cost(used.cost));
        }
    }
    parts.push(units::duration(took));
    while parts.len() > 1 && layout::width(&parts.join(separator)) > width {
        parts.pop();
    }
    Some(parts.join(separator))
}

#[cfg(test)]
mod tests {
    use gpterminal_agent::events::{Totals, TurnEnd};
    use gpterminal_ai::Usage;

    use super::*;

    fn report(rounds: u32, usage: Totals) -> TurnReport {
        TurnReport {
            end: TurnEnd::Complete,
            text: String::new(),
            rounds,
            stored: true,
            usage,
            duration: Duration::from_millis(9_000),
        }
    }

    #[test]
    fn the_line_says_only_what_is_known() {
        let priced = Totals {
            calls: 2,
            usage: Usage {
                input: 1_900,
                cached_input: 200,
                output: 380,
                ..Usage::default()
            },
            cost: 0.0123,
            unpriced_calls: 0,
        };
        // The turn stood at a prompt for the rest of its nine seconds.
        let took = Duration::from_millis(4_200);
        assert_eq!(
            line("claude-sonnet-5-5", &report(2, priced), took, " · ", 80).as_deref(),
            Some("claude-sonnet-5-5 · 2.1k in · 380 out · $0.0123 · 4.2s")
        );
        let partly_priced = Totals {
            unpriced_calls: 1,
            ..priced
        };
        assert_eq!(
            line("local-model", &report(2, partly_priced), took, " - ", 80).as_deref(),
            Some("local-model - 2.1k in - 380 out - 4.2s")
        );
        assert_eq!(
            line(
                "local-model",
                &report(1, Totals::default()),
                took,
                " · ",
                80
            )
            .as_deref(),
            Some("local-model · 4.2s")
        );
        assert_eq!(
            line("any", &report(0, Totals::default()), took, " · ", 80),
            None
        );
    }

    #[test]
    fn on_a_narrow_terminal_the_line_loses_fields_from_the_right() {
        let used = Totals {
            calls: 1,
            usage: Usage {
                input: 2_140,
                output: 380,
                ..Usage::default()
            },
            cost: 0.0123,
            unpriced_calls: 0,
        };
        let report = report(1, used);
        let took = Duration::from_millis(4_200);
        let shown = |width| line("claude-sonnet-5-5", &report, took, " · ", width);
        let whole = "claude-sonnet-5-5 · 2.1k in · 380 out · $0.0123 · 4.2s";
        assert_eq!(shown(whole.chars().count()).as_deref(), Some(whole));
        assert_eq!(
            shown(whole.chars().count() - 1).as_deref(),
            Some("claude-sonnet-5-5 · 2.1k in · 380 out · $0.0123")
        );
        assert_eq!(shown(30).as_deref(), Some("claude-sonnet-5-5 · 2.1k in"));
        // The model is said however little room there is.
        assert_eq!(shown(5).as_deref(), Some("claude-sonnet-5-5"));
    }
}
