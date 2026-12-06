//! Circuit breakers: stop hammering a provider that is failing.
//!
//! Only errors where [`RoninError::trips_breaker`] is true count (5xx, 429, I/O). A 404 means the
//! provider is healthy and answered.

use std::future::Future;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::{Result, RoninError, lock};

str_enum! {
    pub enum CircuitState {
        Closed => "closed",
        Open => "open",
        HalfOpen => "half_open",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CircuitBreakerConfig {
    /// Consecutive failures that open the circuit.
    pub failure_threshold: u32,
    /// How long the circuit stays open before one probe call is let through.
    pub cooldown_secs: u64,
}

impl Default for CircuitBreakerConfig {
    fn default() -> Self {
        Self {
            failure_threshold: 5,
            cooldown_secs: 30,
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Inner {
    Closed { failures: u32 },
    Open { until: Instant },
    HalfOpen { probe_started: Instant },
}

#[derive(Debug)]
pub struct CircuitBreaker {
    name: String,
    config: CircuitBreakerConfig,
    inner: Mutex<Inner>,
}

impl CircuitBreaker {
    pub fn new(name: impl Into<String>, config: CircuitBreakerConfig) -> Self {
        Self {
            name: name.into(),
            config,
            inner: Mutex::new(Inner::Closed { failures: 0 }),
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    fn cooldown(&self) -> Duration {
        Duration::from_secs(self.config.cooldown_secs)
    }

    pub fn state(&self, now: Instant) -> CircuitState {
        match *lock(&self.inner) {
            Inner::Closed { .. } => CircuitState::Closed,
            Inner::Open { until } if now >= until => CircuitState::HalfOpen,
            Inner::Open { .. } => CircuitState::Open,
            Inner::HalfOpen { .. } => CircuitState::HalfOpen,
        }
    }

    /// Permission for one call.
    pub fn acquire(&self, now: Instant) -> Result<()> {
        let mut inner = lock(&self.inner);
        match *inner {
            Inner::Closed { .. } => Ok(()),
            Inner::Open { until } if now >= until => {
                *inner = Inner::HalfOpen { probe_started: now };
                Ok(())
            }
            Inner::Open { until } => Err(self.open_error(until.saturating_duration_since(now))),
            // A probe whose future was dropped never reports back; do not let it wedge the breaker.
            Inner::HalfOpen { probe_started } if now >= probe_started + self.cooldown() => {
                *inner = Inner::HalfOpen { probe_started: now };
                Ok(())
            }
            Inner::HalfOpen { probe_started } => {
                Err(self.open_error((probe_started + self.cooldown()).saturating_duration_since(now)))
            }
        }
    }

    fn open_error(&self, wait: Duration) -> RoninError {
        RoninError::CircuitOpen {
            name: self.name.clone(),
            retry_after_secs: wait.as_secs().max(1),
        }
    }

    pub fn record_success(&self) {
        *lock(&self.inner) = Inner::Closed { failures: 0 };
    }

    /// Returns true when this failure opened the circuit.
    pub fn record_failure(&self, now: Instant) -> bool {
        let mut inner = lock(&self.inner);
        match *inner {
            Inner::Closed { failures } => {
                let failures = failures + 1;
                if failures >= self.config.failure_threshold.max(1) {
                    *inner = Inner::Open {
                        until: now + self.cooldown(),
                    };
                    true
                } else {
                    *inner = Inner::Closed { failures };
                    false
                }
            }
            Inner::HalfOpen { .. } => {
                *inner = Inner::Open {
                    until: now + self.cooldown(),
                };
                true
            }
            Inner::Open { .. } => false,
        }
    }

    pub async fn call<T>(&self, fut: impl Future<Output = Result<T>>) -> Result<T> {
        self.acquire(Instant::now())?;
        let result = fut.await;
        match &result {
            Err(e) if e.trips_breaker() => {
                if self.record_failure(Instant::now()) {
                    tracing::warn!(breaker = %self.name, error = %e, "circuit opened");
                }
            }
            _ => self.record_success(),
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn breaker() -> CircuitBreaker {
        CircuitBreaker::new(
            "llm",
            CircuitBreakerConfig {
                failure_threshold: 2,
                cooldown_secs: 10,
            },
        )
    }

    #[test]
    fn opens_after_threshold_and_probes_after_cooldown() {
        let b = breaker();
        let t0 = Instant::now();
        assert!(!b.record_failure(t0));
        assert!(b.record_failure(t0));
        assert_eq!(b.state(t0), CircuitState::Open);
        assert!(matches!(b.acquire(t0), Err(RoninError::CircuitOpen { .. })));

        let later = t0 + Duration::from_secs(11);
        assert!(b.acquire(later).is_ok(), "one probe allowed");
        assert!(b.acquire(later).is_err(), "only one probe at a time");
        b.record_success();
        assert_eq!(b.state(later), CircuitState::Closed);
    }

    #[test]
    fn failed_probe_reopens() {
        let b = breaker();
        let t0 = Instant::now();
        b.record_failure(t0);
        b.record_failure(t0);
        let later = t0 + Duration::from_secs(11);
        b.acquire(later).unwrap();
        assert!(b.record_failure(later));
        assert_eq!(b.state(later), CircuitState::Open);
    }

    #[tokio::test]
    async fn not_found_does_not_trip() {
        let b = breaker();
        for _ in 0..5 {
            let r: Result<()> = b.call(async { Err(RoninError::not_found("task", "X-1")) }).await;
            assert!(r.is_err());
        }
        assert_eq!(b.state(Instant::now()), CircuitState::Closed);
        for _ in 0..2 {
            let _ = b
                .call(async { Err::<(), _>(RoninError::provider_status("jira", 503, "down")) })
                .await;
        }
        assert_eq!(b.state(Instant::now()), CircuitState::Open);
    }
}
