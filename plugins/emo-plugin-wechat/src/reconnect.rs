use std::time::Duration;

pub const DEFAULT_MAX_RECONNECT_ATTEMPTS: u32 = 10;
pub const DEFAULT_RECONNECT_BASE_MS: u64 = 500;
pub const DEFAULT_RECONNECT_MAX_MS: u64 = 30_000;
pub const MAX_ALLOWED_RECONNECT_ATTEMPTS: u32 = 1_000;

/// Explicit bounded reconnect backoff and attempt budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconnectPolicy {
    pub max_attempts: u32,
    pub base_delay: Duration,
    pub max_delay: Duration,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            max_attempts: DEFAULT_MAX_RECONNECT_ATTEMPTS,
            base_delay: Duration::from_millis(DEFAULT_RECONNECT_BASE_MS),
            max_delay: Duration::from_millis(DEFAULT_RECONNECT_MAX_MS),
        }
    }
}

impl ReconnectPolicy {
    pub fn validated(max_attempts: u32, base_ms: u64, max_ms: u64) -> Self {
        let max_attempts = max_attempts.clamp(1, MAX_ALLOWED_RECONNECT_ATTEMPTS);
        let base_ms = base_ms.clamp(1, 60_000);
        let max_ms = max_ms.clamp(base_ms, 300_000);
        Self {
            max_attempts,
            base_delay: Duration::from_millis(base_ms),
            max_delay: Duration::from_millis(max_ms),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ReconnectBudget {
    policy: ReconnectPolicy,
    attempts: u32,
}

impl ReconnectBudget {
    pub fn new(policy: ReconnectPolicy) -> Self {
        Self {
            policy,
            attempts: 0,
        }
    }

    pub fn attempts(&self) -> u32 {
        self.attempts
    }

    pub fn max_attempts(&self) -> u32 {
        self.policy.max_attempts
    }

    /// Consume one retry from the budget and return the bounded exponential
    /// backoff delay, or `None` once the budget is exhausted.
    pub fn next_delay(&mut self) -> Option<Duration> {
        if self.attempts >= self.policy.max_attempts {
            return None;
        }
        let exp = self.attempts.min(16);
        let multiplier = 1_u64.checked_shl(exp).unwrap_or(u64::MAX);
        let delay_ms = self
            .policy
            .base_delay
            .as_millis()
            .saturating_mul(u128::from(multiplier))
            .min(self.policy.max_delay.as_millis());
        self.attempts = self.attempts.saturating_add(1);
        Some(Duration::from_millis(delay_ms as u64))
    }

    pub fn reset(&mut self) {
        self.attempts = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_caps_backoff_and_exhausts_deterministically() {
        let policy = ReconnectPolicy::validated(3, 10, 25);
        let mut budget = ReconnectBudget::new(policy);
        assert_eq!(budget.next_delay(), Some(Duration::from_millis(10)));
        assert_eq!(budget.next_delay(), Some(Duration::from_millis(20)));
        assert_eq!(budget.next_delay(), Some(Duration::from_millis(25)));
        assert_eq!(budget.next_delay(), None);
        assert_eq!(budget.attempts(), 3);

        budget.reset();
        assert_eq!(budget.attempts(), 0);
        assert_eq!(budget.next_delay(), Some(Duration::from_millis(10)));
    }
}
