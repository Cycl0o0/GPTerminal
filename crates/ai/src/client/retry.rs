//! When a failed request is sent again, and how long to wait first.
//!
//! One policy for every provider and every kind of call: chat, model
//! listing, images, speech. Which failures qualify is
//! [`AiError::is_retryable`]; when a retry is allowed at all is the rule of
//! [`Provider::stream`](crate::Provider::stream).

use std::future::Future;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::error::AiError;

/// A request failed before any of its response arrived and is sent again.
#[derive(Debug, Clone, PartialEq)]
pub struct RetryNotice {
    /// The attempt that failed, counted from 1.
    pub attempt: u32,
    /// How many attempts the request gets in all.
    pub max_attempts: u32,
    /// How long the client waits before the next attempt.
    pub delay: Duration,
    pub error: AiError,
}

/// Told about every retry of the calls whose events the caller does not see:
/// the one-shot helpers, model listing and the media endpoints. A front end
/// uses it to show that the wait is a retry and not a hang.
pub type RetryObserver = Arc<dyn Fn(&RetryNotice) + Send + Sync>;

#[derive(Debug, Clone, Copy)]
pub(crate) struct RetryPolicy {
    pub max_attempts: u32,
    /// The wait after the first failure; it doubles with every further one.
    pub first_delay: Duration,
    /// The longest `Retry-After` that is waited out.
    pub max_retry_after: Duration,
}

impl RetryPolicy {
    pub(crate) const STANDARD: RetryPolicy = RetryPolicy {
        max_attempts: 3,
        first_delay: Duration::from_millis(500),
        max_retry_after: Duration::from_secs(30),
    };

    /// How long to wait before the request is sent again after its
    /// `attempt`-th failure; `None` when that failure is final.
    ///
    /// A `Retry-After` is a minimum and is waited out exactly. A server that
    /// asks for more than the cap is not asked again sooner: the error goes
    /// to the user, whose hint then says how long to wait.
    pub(crate) fn delay_after(&self, error: &AiError, attempt: u32) -> Option<Duration> {
        if attempt >= self.max_attempts || !error.is_retryable() {
            return None;
        }
        match error.retry_after() {
            Some(wait) if wait > self.max_retry_after => None,
            Some(wait) => Some(wait),
            None => {
                let doublings = attempt.saturating_sub(1).min(16);
                Some(jittered(self.first_delay.saturating_mul(1 << doublings)))
            }
        }
    }

    /// Runs `call` until it succeeds, fails for good or is cancelled.
    pub(crate) async fn run<T, F, Fut>(
        &self,
        cancel: &CancellationToken,
        observer: Option<&RetryObserver>,
        mut call: F,
    ) -> Result<T, AiError>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, AiError>>,
    {
        let mut attempt = 1;
        loop {
            let error = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(AiError::Cancelled),
                result = call() => match result {
                    Ok(value) => return Ok(value),
                    Err(error) => error,
                },
            };
            let Some(delay) = self.delay_after(&error, attempt) else {
                return Err(error);
            };
            if let Some(observer) = observer {
                observer(&RetryNotice {
                    attempt,
                    max_attempts: self.max_attempts,
                    delay,
                    error,
                });
            }
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(AiError::Cancelled),
                () = tokio::time::sleep(delay) => {}
            }
            attempt += 1;
        }
    }
}

/// Shortens `delay` by up to a quarter, so that clients which failed
/// together do not come back together. The standard library's hasher keys
/// are the one source of randomness available without a dependency.
fn jittered(delay: Duration) -> Duration {
    let random = RandomState::new().build_hasher().finish();
    let fraction = (random % 1024) as f64 / 1024.0;
    delay.mul_f64(1.0 - fraction / 4.0)
}

#[cfg(test)]
mod tests {
    use gpterminal_core::settings::ProviderKind;

    use super::*;
    use crate::error::ApiError;

    fn status(code: u16) -> AiError {
        ApiError::new(ProviderKind::OpenAi, code, "failed").into()
    }

    fn asks_to_wait(seconds: u64) -> AiError {
        ApiError::new(ProviderKind::OpenAi, 429, "slow down")
            .with_retry_after(Some(Duration::from_secs(seconds)))
            .into()
    }

    #[test]
    fn the_backoff_doubles_from_half_a_second_and_is_shortened_by_at_most_a_quarter() {
        let policy = RetryPolicy::STANDARD;
        for _ in 0..200 {
            let first = policy.delay_after(&status(503), 1).unwrap();
            assert!(
                first > Duration::from_millis(374) && first <= Duration::from_millis(500),
                "{first:?}"
            );
            let second = policy.delay_after(&status(503), 2).unwrap();
            assert!(
                second > Duration::from_millis(749) && second <= Duration::from_millis(1000),
                "{second:?}"
            );
        }
    }

    #[test]
    fn the_third_failure_is_final() {
        let policy = RetryPolicy::STANDARD;
        assert_eq!(policy.delay_after(&status(503), 3), None);
        assert_eq!(policy.delay_after(&asks_to_wait(1), 3), None);
    }

    #[test]
    fn only_retryable_failures_are_retried() {
        let policy = RetryPolicy::STANDARD;
        for code in [400, 401, 403, 404, 422] {
            assert_eq!(policy.delay_after(&status(code), 1), None, "status {code}");
        }
        let quota: AiError = ApiError::new(ProviderKind::OpenAi, 429, "out of credit")
            .permanent()
            .into();
        assert_eq!(policy.delay_after(&quota, 1), None);
        assert_eq!(policy.delay_after(&AiError::Cancelled, 1), None);
        assert!(policy.delay_after(&AiError::network("reset"), 1).is_some());
    }

    #[test]
    fn retry_after_is_waited_out_exactly_up_to_thirty_seconds() {
        let policy = RetryPolicy::STANDARD;
        assert_eq!(
            policy.delay_after(&asks_to_wait(7), 1),
            Some(Duration::from_secs(7))
        );
        assert_eq!(
            policy.delay_after(&asks_to_wait(30), 2),
            Some(Duration::from_secs(30))
        );
        assert_eq!(policy.delay_after(&asks_to_wait(31), 1), None);
    }
}
