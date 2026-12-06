//! Exponential backoff for flaky network calls.
//!
//! The arena endpoint is a public HTTP service: it may rate-limit us, restart
//! or briefly 502 during a deploy. Every call that leaves the process is
//! wrapped into [`RetryPolicy::run`], which retries with exponentially growing
//! delays (with jitter, so parallel bots do not synchronise their retries).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;

use crate::config::RetrySettings;

/// Exponential backoff policy.
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    /// Total number of attempts, including the first one.
    pub max_attempts: u32,
    /// Delay before the second attempt.
    pub base_delay: Duration,
    /// Upper bound for a single delay.
    pub max_delay: Duration,
}

impl RetryPolicy {
    /// Builds a policy from the environment-derived settings.
    pub fn new(settings: RetrySettings) -> Self {
        Self {
            max_attempts: settings.max_attempts.max(1),
            base_delay: settings.base_delay,
            max_delay: settings.max_delay,
        }
    }

    /// Deterministic delay for a 1-based attempt number (without jitter).
    pub fn backoff(&self, attempt: u32) -> Duration {
        let exponent = attempt.saturating_sub(1).min(16);
        let factor = 1u32 << exponent;
        let scaled = self.base_delay.saturating_mul(factor);
        scaled.min(self.max_delay)
    }

    /// Delay for a 1-based attempt number, with ±25% jitter applied downwards.
    pub fn delay(&self, attempt: u32) -> Duration {
        let base = self.backoff(attempt);
        if base.is_zero() {
            return base;
        }
        let millis = base.as_millis().max(1) as u64;
        // 0.75..=1.0 of the base delay
        let factor = 750 + (jitter_seed() % 251);
        Duration::from_millis(millis.saturating_mul(factor) / 1_000)
    }

    /// Runs `op` against `ctx` until it succeeds or the attempts are exhausted.
    ///
    /// The operation receives a fresh mutable borrow of `ctx` on every attempt,
    /// which keeps the helper usable with `&mut self` style API clients:
    ///
    /// ```ignore
    /// policy.run("arena_state", &mut self.api, |api| Box::pin(async move { api.state().await })).await
    /// ```
    pub async fn run<T, C, F>(&self, label: &str, ctx: &mut C, mut op: F) -> Result<T>
    where
        F: for<'a> FnMut(&'a mut C) -> BoxOp<'a, T>,
    {
        let mut attempt = 1;
        loop {
            match op(ctx).await {
                Ok(value) => return Ok(value),
                Err(err) if attempt >= self.max_attempts => {
                    return Err(err.context(format!(
                        "{label}: не удалось выполнить после {attempt} попыток"
                    )));
                }
                Err(err) => {
                    let pause = self.delay(attempt);
                    tracing::warn!(
                        attempt,
                        max_attempts = self.max_attempts,
                        retry_in_ms = pause.as_millis() as u64,
                        error = %format!("{err:#}"),
                        "{label}: ошибка, повторяю"
                    );
                    tokio::time::sleep(pause).await;
                    attempt += 1;
                }
            }
        }
    }
}

/// Boxed future used by [`RetryPolicy::run`] to keep the borrow of the context
/// explicit (Rust cannot express a closure family returning a borrowing future
/// without boxing).
pub type BoxOp<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = Result<T>> + Send + 'a>>;

/// Cheap, dependency-free jitter source.
fn jitter_seed() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let address = &nanos as *const u64 as usize as u64;
    let mut x = nanos ^ address.rotate_left(17) ^ 0x9E37_79B9_7F4A_7C15;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    x
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> RetryPolicy {
        RetryPolicy {
            max_attempts: 4,
            base_delay: Duration::from_millis(10),
            max_delay: Duration::from_millis(40),
        }
    }

    #[test]
    fn backoff_grows_exponentially_and_is_capped() {
        let policy = policy();
        assert_eq!(policy.backoff(1), Duration::from_millis(10));
        assert_eq!(policy.backoff(2), Duration::from_millis(20));
        assert_eq!(policy.backoff(3), Duration::from_millis(40));
        assert_eq!(policy.backoff(4), Duration::from_millis(40));
        assert_eq!(policy.backoff(99), Duration::from_millis(40));
    }

    #[test]
    fn jittered_delay_stays_within_bounds() {
        let policy = RetryPolicy {
            max_attempts: 3,
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(30),
        };
        for attempt in 1..=4 {
            let delay = policy.delay(attempt);
            let base = policy.backoff(attempt);
            assert!(delay >= base.mul_f64(0.74), "{delay:?} < {base:?}");
            assert!(delay <= base, "{delay:?} > {base:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn retries_until_success() {
        let policy = policy();
        let mut calls = 0u32;
        let result: Result<u32> = policy
            .run("test", &mut calls, |calls| {
                Box::pin(async move {
                    *calls += 1;
                    if *calls < 3 {
                        anyhow::bail!("boom {}", *calls);
                    }
                    Ok(*calls)
                })
            })
            .await;
        assert_eq!(result.expect("third attempt succeeds"), 3);
        assert_eq!(calls, 3);
    }

    #[tokio::test(start_paused = true)]
    async fn gives_up_after_max_attempts() {
        let policy = RetryPolicy {
            max_attempts: 3,
            ..policy()
        };
        let mut calls = 0u32;
        let result: Result<()> = policy
            .run("test", &mut calls, |calls| {
                Box::pin(async move {
                    *calls += 1;
                    anyhow::bail!("always broken")
                })
            })
            .await;
        let message = format!("{:#}", result.expect_err("must fail"));
        assert!(message.contains("3 попыток"), "{message}");
        assert_eq!(calls, 3);
    }
}
