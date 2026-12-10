//! The contract between the AI client and whatever keeps the books: the
//! client is compiled against the items here and knows nothing else about
//! usage accounting.

use std::fmt;

use crate::settings::EndpointKind;

/// Tokens of one model call, in the classes providers bill separately.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenUsage {
    /// Input tokens billed at the full rate.
    pub input: u64,
    /// Input tokens read from a prompt cache.
    pub cached_input: u64,
    /// Input tokens written to a prompt cache.
    pub cache_write: u64,
    /// Output tokens, hidden reasoning included.
    pub output: u64,
}

impl TokenUsage {
    /// Counts come from providers, custom servers included: one absurd
    /// number must not overflow.
    pub fn total(&self) -> u64 {
        self.input
            .saturating_add(self.cached_input)
            .saturating_add(self.cache_write)
            .saturating_add(self.output)
    }
}

/// The monthly cost limit has been reached. The text is what 3.x printed and
/// already names the next step.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BudgetExceeded {
    pub limit: f64,
    pub spent: f64,
}

impl fmt::Display for BudgetExceeded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "monthly cost limit reached (${:.4} / ${:.2}). Adjust with: gpterminal config set cost_limit <amount>",
            self.spent, self.limit
        )
    }
}

impl std::error::Error for BudgetExceeded {}

/// Where the AI client reports what a request cost.
pub trait UsageSink: Send + Sync {
    /// Called before every request; an error stops the request.
    fn check_budget(&self) -> Result<(), BudgetExceeded>;

    /// Called once per model call with whatever the provider reported,
    /// including for calls that failed or were cancelled part-way.
    /// `endpoint` says whose service answered: the known prices are the
    /// vendors' and do not apply anywhere else.
    fn record(&self, model: &str, usage: TokenUsage, endpoint: EndpointKind);
}

/// Records nothing and never refuses.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoUsage;

impl UsageSink for NoUsage {
    fn check_budget(&self) -> Result<(), BudgetExceeded> {
        Ok(())
    }

    fn record(&self, _model: &str, _usage: TokenUsage, _endpoint: EndpointKind) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_budget_message_is_the_3x_text() {
        let error = BudgetExceeded {
            limit: 2.0,
            spent: 2.34567,
        };
        assert_eq!(
            error.to_string(),
            "monthly cost limit reached ($2.3457 / $2.00). Adjust with: gpterminal config set cost_limit <amount>"
        );
    }

    #[test]
    fn the_no_op_sink_never_refuses() {
        let sink: &dyn UsageSink = &NoUsage;
        sink.record(
            "any-model",
            TokenUsage {
                input: 1,
                cached_input: 2,
                cache_write: 3,
                output: 4,
            },
            EndpointKind::Vendor,
        );
        assert_eq!(sink.check_budget(), Ok(()));
    }

    #[test]
    fn the_total_adds_every_class_and_stops_at_the_largest_number() {
        let usage = TokenUsage {
            input: 1,
            cached_input: 2,
            cache_write: 3,
            output: 4,
        };
        assert_eq!(usage.total(), 10);
        let absurd = TokenUsage {
            input: u64::MAX,
            output: u64::MAX,
            ..usage
        };
        assert_eq!(absurd.total(), u64::MAX);
    }
}
