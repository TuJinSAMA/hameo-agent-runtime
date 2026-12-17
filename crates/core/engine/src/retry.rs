use hameo_llm::LlmError;
use serde::Deserialize;
use serde::Serialize;

use crate::runtime::EngineError;

/// Default maximum number of retry attempts after an initial transient provider failure.
pub const DEFAULT_MAX_RETRIES: u32 = 3;
/// Default initial exponential backoff delay in milliseconds before the first retry.
pub const DEFAULT_INITIAL_BACKOFF_MS: u64 = 500;
/// Default maximum single-retry backoff cap in milliseconds.
pub const DEFAULT_MAX_BACKOFF_MS: u64 = 30_000;
/// Default cumulative retry delay ceiling in milliseconds per step.
pub const DEFAULT_MAX_TOTAL_RETRY_MS: u64 = 120_000;
/// Default additive jitter percentage (`0..=100`) applied to computed exponential backoff.
pub const DEFAULT_JITTER_PERCENT: u8 = 25;

/// Unvalidated retry and backoff configuration for transient model provider errors.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryPolicyRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_backoff_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_backoff_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_total_retry_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jitter_percent: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jitter_seed: Option<u64>,
}

impl RetryPolicyRequest {
    /// Returns a request disabling provider retries (`max_retries = 0`).
    #[must_use]
    pub const fn disabled() -> Self {
        Self {
            max_retries: Some(0),
            initial_backoff_ms: None,
            max_backoff_ms: None,
            max_total_retry_ms: None,
            jitter_percent: None,
            jitter_seed: None,
        }
    }

    /// Materializes defaults explicitly and validates all retry bounds.
    ///
    /// # Errors
    /// Returns [`EngineError::InvalidConfig`] when backoff, total budget, or jitter bounds
    /// are invalid.
    pub fn resolve(self) -> Result<RetryPolicySpec, EngineError> {
        let max_retries = self.max_retries.unwrap_or(DEFAULT_MAX_RETRIES);
        let initial_backoff_ms = self
            .initial_backoff_ms
            .unwrap_or(DEFAULT_INITIAL_BACKOFF_MS);
        if initial_backoff_ms == 0 {
            return Err(EngineError::InvalidConfig(
                "retry_policy.initial_backoff_ms must be at least 1".to_owned(),
            ));
        }

        let max_backoff_ms = self.max_backoff_ms.unwrap_or(DEFAULT_MAX_BACKOFF_MS);
        if max_backoff_ms < initial_backoff_ms {
            return Err(EngineError::InvalidConfig(format!(
                "retry_policy.max_backoff_ms ({max_backoff_ms}) must be >= initial_backoff_ms ({initial_backoff_ms})"
            )));
        }

        let max_total_retry_ms = self
            .max_total_retry_ms
            .unwrap_or(DEFAULT_MAX_TOTAL_RETRY_MS);
        if max_retries > 0 && max_total_retry_ms == 0 {
            return Err(EngineError::InvalidConfig(
                "retry_policy.max_total_retry_ms must be at least 1 when max_retries > 0"
                    .to_owned(),
            ));
        }

        let jitter_percent = self.jitter_percent.unwrap_or(DEFAULT_JITTER_PERCENT);
        if jitter_percent > 100 {
            return Err(EngineError::InvalidConfig(format!(
                "retry_policy.jitter_percent must be <= 100, got {jitter_percent}"
            )));
        }

        Ok(RetryPolicySpec {
            max_retries,
            initial_backoff_ms,
            max_backoff_ms,
            max_total_retry_ms,
            jitter_percent,
            jitter_seed: self.jitter_seed,
        })
    }
}

/// Resolved retry parameters driving exponential backoff, jitter, `Retry-After`, and caps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryPolicySpec {
    pub max_retries: u32,
    pub initial_backoff_ms: u64,
    pub max_backoff_ms: u64,
    pub max_total_retry_ms: u64,
    pub jitter_percent: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jitter_seed: Option<u64>,
}

/// Computed decision permitting one retry attempt after a transient provider error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetryDecision {
    pub attempt: u32,
    pub max_attempts: u32,
    pub delay_ms: u64,
    pub retry_after_ms: Option<u64>,
    pub status_code: Option<u16>,
}

impl RetryPolicySpec {
    /// Returns a validated specification with retries disabled (`max_retries = 0`).
    #[must_use]
    pub const fn disabled() -> Self {
        Self {
            max_retries: 0,
            initial_backoff_ms: DEFAULT_INITIAL_BACKOFF_MS,
            max_backoff_ms: DEFAULT_MAX_BACKOFF_MS,
            max_total_retry_ms: DEFAULT_MAX_TOTAL_RETRY_MS,
            jitter_percent: DEFAULT_JITTER_PERCENT,
            jitter_seed: None,
        }
    }

    /// Computes the retry delay in milliseconds for 1-based retry `attempt`.
    ///
    /// Positive `retry_after_ms` values supplied by the provider take precedence over
    /// computed exponential backoff + jitter.
    #[must_use]
    pub fn compute_delay_ms(&self, attempt: u32, retry_after_ms: Option<u64>, entropy: u64) -> u64 {
        let shift = attempt.saturating_sub(1).min(31);
        let multiplier = 1u64 << shift;
        let base = self
            .initial_backoff_ms
            .saturating_mul(multiplier)
            .min(self.max_backoff_ms);
        let jitter_max = base.saturating_mul(u64::from(self.jitter_percent)) / 100;
        let jitter = if jitter_max == 0 {
            0
        } else {
            let mixed = splitmix64(self.jitter_seed.unwrap_or(entropy) ^ u64::from(attempt));
            mixed % (jitter_max + 1)
        };
        let backoff = base.saturating_add(jitter).min(self.max_backoff_ms);

        match retry_after_ms {
            Some(ra) if ra > 0 => ra,
            _ => backoff,
        }
    }

    /// Evaluates whether `err` should be retried at 1-based retry `next_attempt`.
    #[must_use]
    pub fn next_retry(
        &self,
        err: &LlmError,
        next_attempt: u32,
        spent_ms: u64,
        entropy: u64,
    ) -> Option<RetryDecision> {
        if !err.is_retryable() || next_attempt == 0 || next_attempt > self.max_retries {
            return None;
        }
        let retry_after_ms = err.retry_after_ms();
        let delay_ms = self.compute_delay_ms(next_attempt, retry_after_ms, entropy);
        if spent_ms.saturating_add(delay_ms) > self.max_total_retry_ms {
            return None;
        }
        Some(RetryDecision {
            attempt: next_attempt,
            max_attempts: self.max_retries,
            delay_ms,
            retry_after_ms,
            status_code: err.status_code(),
        })
    }
}

const fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[cfg(test)]
mod tests {
    use hameo_llm::LlmError;

    use super::DEFAULT_INITIAL_BACKOFF_MS;
    use super::DEFAULT_JITTER_PERCENT;
    use super::DEFAULT_MAX_BACKOFF_MS;
    use super::DEFAULT_MAX_RETRIES;
    use super::DEFAULT_MAX_TOTAL_RETRY_MS;
    use super::RetryPolicyRequest;
    use super::RetryPolicySpec;
    use crate::runtime::EngineError;

    #[test]
    fn resolves_defaults_and_rejects_invalid_retry_bounds() {
        let spec = RetryPolicyRequest::default()
            .resolve()
            .expect("default retry policy");
        assert_eq!(spec.max_retries, DEFAULT_MAX_RETRIES);
        assert_eq!(spec.initial_backoff_ms, DEFAULT_INITIAL_BACKOFF_MS);
        assert_eq!(spec.max_backoff_ms, DEFAULT_MAX_BACKOFF_MS);
        assert_eq!(spec.max_total_retry_ms, DEFAULT_MAX_TOTAL_RETRY_MS);
        assert_eq!(spec.jitter_percent, DEFAULT_JITTER_PERCENT);

        assert_eq!(RetryPolicySpec::disabled().max_retries, 0);

        let err = RetryPolicyRequest {
            initial_backoff_ms: Some(0),
            ..RetryPolicyRequest::default()
        }
        .resolve()
        .expect_err("zero initial backoff rejected");
        assert!(matches!(err, EngineError::InvalidConfig(_)));

        let err = RetryPolicyRequest {
            initial_backoff_ms: Some(500),
            max_backoff_ms: Some(400),
            ..RetryPolicyRequest::default()
        }
        .resolve()
        .expect_err("max_backoff < initial rejected");
        assert!(matches!(err, EngineError::InvalidConfig(_)));

        let err = RetryPolicyRequest {
            max_retries: Some(1),
            max_total_retry_ms: Some(0),
            ..RetryPolicyRequest::default()
        }
        .resolve()
        .expect_err("zero total retry budget rejected");
        assert!(matches!(err, EngineError::InvalidConfig(_)));

        let err = RetryPolicyRequest {
            jitter_percent: Some(101),
            ..RetryPolicyRequest::default()
        }
        .resolve()
        .expect_err("jitter > 100 rejected");
        assert!(matches!(err, EngineError::InvalidConfig(_)));
    }

    #[test]
    fn computes_exponential_backoff_deterministic_jitter_retry_after_and_caps() {
        let spec = RetryPolicyRequest {
            max_retries: Some(3),
            initial_backoff_ms: Some(100),
            max_backoff_ms: Some(350),
            max_total_retry_ms: Some(2_000),
            jitter_percent: Some(20),
            jitter_seed: Some(42),
        }
        .resolve()
        .expect("resolve");

        // Attempt 1 base=100, jitter in [0..=20] -> [100..=120]
        let d1 = spec.compute_delay_ms(1, None, 999);
        assert!((100..=120).contains(&d1), "d1={d1}");
        assert_eq!(d1, spec.compute_delay_ms(1, None, 111)); // deterministic with jitter_seed

        // Attempt 2 base=200, jitter in [0..=40] -> [200..=240]
        let d2 = spec.compute_delay_ms(2, None, 0);
        assert!((200..=240).contains(&d2), "d2={d2}");

        // Attempt 3 base=400 capped to 350
        let d3 = spec.compute_delay_ms(3, None, 0);
        assert_eq!(d3, 350);

        // Retry-After takes precedence when positive.
        let rate_limited = LlmError::rate_limited_with_retry_after("429", Some(1_000));
        let decision = spec
            .next_retry(&rate_limited, 1, 500, 0)
            .expect("retry allowed");
        assert_eq!(decision.delay_ms, 1_000);
        assert_eq!(decision.retry_after_ms, Some(1_000));
        assert_eq!(decision.status_code, Some(429));

        // Huge Retry-After exceeding max_total_retry_ms stops retrying.
        let huge = LlmError::rate_limited_with_retry_after("429", Some(5_000));
        assert!(spec.next_retry(&huge, 1, 0, 0).is_none());

        // Non-retryable error never retries.
        let auth = LlmError::AuthenticationFailed("bad key".to_owned());
        assert!(spec.next_retry(&auth, 1, 0, 0).is_none());

        // Exceeding max_retries stops retrying.
        let server_err = LlmError::HttpStatus {
            status: 503,
            message: "unavailable".to_owned(),
            retryable: true,
            retry_after_ms: None,
        };
        assert!(spec.next_retry(&server_err, 4, 0, 0).is_none());
    }
}
