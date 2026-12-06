//! Token and cost budgets per task.

use std::fmt;
use std::iter::Sum;
use std::ops::{Add, AddAssign};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::lock;
use crate::traits::llm::TokenUsage;

/// US dollars, held as integer micro-dollars so sums never drift. Serialised as a plain dollar
/// amount (`5.0`) so config files and the API stay readable.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Usd(u64);

impl Usd {
    pub const ZERO: Usd = Usd(0);

    pub const fn from_micros(micros: u64) -> Self {
        Self(micros)
    }

    /// Negative and non-finite amounts become zero.
    pub fn from_dollars(dollars: f64) -> Self {
        if dollars.is_finite() && dollars > 0.0 {
            Self((dollars * 1_000_000.0).round() as u64)
        } else {
            Self::ZERO
        }
    }

    pub const fn micros(self) -> u64 {
        self.0
    }

    pub fn dollars(self) -> f64 {
        self.0 as f64 / 1_000_000.0
    }
}

impl fmt::Display for Usd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "${:.4}", self.dollars())
    }
}

impl fmt::Debug for Usd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl Add for Usd {
    type Output = Usd;
    fn add(self, rhs: Usd) -> Usd {
        Usd(self.0.saturating_add(rhs.0))
    }
}

impl AddAssign for Usd {
    fn add_assign(&mut self, rhs: Usd) {
        *self = *self + rhs;
    }
}

impl Sum for Usd {
    fn sum<I: Iterator<Item = Usd>>(iter: I) -> Usd {
        iter.fold(Usd::ZERO, Add::add)
    }
}

impl Serialize for Usd {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_f64(self.dollars())
    }
}

impl<'de> Deserialize<'de> for Usd {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let dollars = f64::deserialize(deserializer)?;
        if !dollars.is_finite() || dollars < 0.0 {
            return Err(D::Error::custom("USD amount must be a finite, non-negative number"));
        }
        Ok(Usd::from_dollars(dollars))
    }
}

/// Hard limits for one run. `None` means unlimited.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Budget {
    pub max_tokens: Option<u64>,
    pub max_cost: Option<Usd>,
    pub max_llm_calls: Option<u32>,
    pub max_steps: Option<u32>,
    pub max_wall_clock_secs: Option<u64>,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            max_tokens: Some(400_000),
            max_cost: Some(Usd::from_dollars(5.0)),
            max_llm_calls: Some(150),
            max_steps: Some(60),
            max_wall_clock_secs: Some(3_600),
        }
    }
}

str_enum! {
    pub enum BudgetLimit {
        Tokens => "tokens",
        Cost => "cost",
        LlmCalls => "llm_calls",
        Steps => "steps",
        WallClock => "wall_clock",
    }
}

/// Which limit was crossed. `used`/`max` are in the limit's unit (micro-dollars for cost).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetExceeded {
    pub limit: BudgetLimit,
    pub used: u64,
    pub max: u64,
}

impl fmt::Display for BudgetExceeded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.limit {
            BudgetLimit::Cost => write!(f, "cost {} > {}", Usd(self.used), Usd(self.max)),
            BudgetLimit::WallClock => write!(f, "wall clock {}s > {}s", self.used, self.max),
            other => write!(f, "{other} {} > {}", self.used, self.max),
        }
    }
}

impl Budget {
    /// Escalate instead of continuing when the projected finish exceeds a limit by more than this.
    pub const ESCALATION_RATIO: f64 = 1.2;

    pub fn unlimited() -> Self {
        Self {
            max_tokens: None,
            max_cost: None,
            max_llm_calls: None,
            max_steps: None,
            max_wall_clock_secs: None,
        }
    }

    fn measurements(&self, usage: &Usage, elapsed: Duration) -> [(BudgetLimit, u64, Option<u64>); 5] {
        [
            (BudgetLimit::Tokens, usage.total_tokens(), self.max_tokens),
            (BudgetLimit::Cost, usage.cost.micros(), self.max_cost.map(Usd::micros)),
            (
                BudgetLimit::LlmCalls,
                u64::from(usage.llm_calls),
                self.max_llm_calls.map(u64::from),
            ),
            (
                BudgetLimit::Steps,
                u64::from(usage.steps),
                self.max_steps.map(u64::from),
            ),
            (BudgetLimit::WallClock, elapsed.as_secs(), self.max_wall_clock_secs),
        ]
    }

    /// Reaching a limit exactly is allowed; going past it is not.
    pub fn check(&self, usage: &Usage, elapsed: Duration) -> Result<(), BudgetExceeded> {
        for (limit, used, max) in self.measurements(usage, elapsed) {
            if let Some(max) = max
                && used > max
            {
                return Err(BudgetExceeded { limit, used, max });
            }
        }
        Ok(())
    }

    /// `Some` when a projected total overshoots a limit by more than [`Self::ESCALATION_RATIO`]:
    /// the run should escalate now rather than spend its way into the wall.
    pub fn check_projection(&self, projected: &Usage) -> Option<BudgetExceeded> {
        self.measurements(projected, Duration::ZERO)
            .into_iter()
            .filter(|(limit, ..)| *limit != BudgetLimit::WallClock)
            .find_map(|(limit, used, max)| {
                let max = max?;
                (used as f64 > max as f64 * Self::ESCALATION_RATIO).then_some(BudgetExceeded { limit, used, max })
            })
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cost: Usd,
    pub llm_calls: u32,
    pub steps: u32,
}

impl Usage {
    pub fn total_tokens(&self) -> u64 {
        self.prompt_tokens + self.completion_tokens
    }

    pub fn record_llm(&mut self, tokens: &TokenUsage, cost: Usd) {
        self.prompt_tokens += tokens.prompt_tokens;
        self.completion_tokens += tokens.completion_tokens;
        self.cost += cost;
        self.llm_calls += 1;
    }
}

/// Live budget accounting for one run. Spend is recorded before it is checked: the tokens are
/// already gone, and the next call is what the limit should stop.
#[derive(Debug)]
pub struct BudgetTracker {
    budget: Budget,
    usage: Mutex<Usage>,
    started: Instant,
}

impl BudgetTracker {
    /// `carried` is usage from earlier attempts of the same run, so a resume cannot reset spend.
    /// Wall clock counts from now: time spent paused or queued is not charged.
    pub fn new(budget: Budget, carried: Usage) -> Self {
        Self {
            budget,
            usage: Mutex::new(carried),
            started: Instant::now(),
        }
    }

    pub fn budget(&self) -> &Budget {
        &self.budget
    }

    pub fn snapshot(&self) -> Usage {
        *lock(&self.usage)
    }

    pub fn check(&self) -> Result<(), BudgetExceeded> {
        self.budget.check(&self.snapshot(), self.started.elapsed())
    }

    /// Before a model call: refuse the call that would certainly go past a limit. The call count
    /// is at its maximum, or tokens or cost have already reached theirs (a call always spends
    /// some). Without this, the limit only stops the call *after* the one that crossed it.
    pub fn check_before_llm(&self) -> Result<(), BudgetExceeded> {
        self.check()?;
        let usage = self.snapshot();
        let next = [
            (
                BudgetLimit::LlmCalls,
                u64::from(usage.llm_calls) + 1,
                self.budget.max_llm_calls.map(u64::from),
            ),
            (BudgetLimit::Tokens, usage.total_tokens() + 1, self.budget.max_tokens),
            (
                BudgetLimit::Cost,
                usage.cost.micros() + 1,
                self.budget.max_cost.map(Usd::micros),
            ),
        ];
        for (limit, used, max) in next {
            if let Some(max) = max
                && used > max
            {
                return Err(BudgetExceeded { limit, used, max });
            }
        }
        Ok(())
    }

    pub fn record_llm(&self, tokens: &TokenUsage, cost: Usd) -> Result<(), BudgetExceeded> {
        lock(&self.usage).record_llm(tokens, cost);
        self.check()
    }

    pub fn record_step(&self) -> Result<(), BudgetExceeded> {
        lock(&self.usage).steps += 1;
        self.check()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usd_round_trips_as_dollars() {
        let v = Usd::from_dollars(1.234_567);
        assert_eq!(v.micros(), 1_234_567);
        assert_eq!(serde_json::to_string(&v).unwrap(), "1.234567");
        assert_eq!(serde_json::from_str::<Usd>("1.234567").unwrap(), v);
        assert!(serde_json::from_str::<Usd>("-1").is_err());
        assert_eq!(v.to_string(), "$1.2346");
    }

    #[test]
    fn limit_is_inclusive() {
        let budget = Budget {
            max_llm_calls: Some(2),
            ..Budget::unlimited()
        };
        let mut usage = Usage {
            llm_calls: 2,
            ..Usage::default()
        };
        assert!(budget.check(&usage, Duration::ZERO).is_ok());
        usage.llm_calls = 3;
        let err = budget.check(&usage, Duration::ZERO).unwrap_err();
        assert_eq!(err.limit, BudgetLimit::LlmCalls);
    }

    #[test]
    fn refuses_the_call_past_a_limit_before_it_is_made() {
        let tracker = BudgetTracker::new(
            Budget {
                max_llm_calls: Some(2),
                max_cost: Some(Usd::from_dollars(1.0)),
                ..Budget::unlimited()
            },
            Usage::default(),
        );
        let tokens = TokenUsage {
            prompt_tokens: 10,
            completion_tokens: 5,
        };
        assert!(tracker.check_before_llm().is_ok());
        tracker.record_llm(&tokens, Usd::from_dollars(0.1)).unwrap();
        assert!(tracker.check_before_llm().is_ok());
        tracker.record_llm(&tokens, Usd::from_dollars(0.1)).unwrap();
        assert_eq!(
            tracker.check_before_llm().unwrap_err().limit,
            BudgetLimit::LlmCalls,
            "a third call is never made"
        );

        let spent = BudgetTracker::new(
            Budget {
                max_cost: Some(Usd::from_dollars(1.0)),
                ..Budget::unlimited()
            },
            Usage {
                cost: Usd::from_dollars(1.0),
                ..Usage::default()
            },
        );
        assert!(spent.check().is_ok(), "reaching the limit exactly is allowed");
        assert_eq!(
            spent.check_before_llm().unwrap_err().limit,
            BudgetLimit::Cost,
            "but nothing more is spent"
        );
    }

    #[test]
    fn projection_escalates_only_past_twenty_percent() {
        let budget = Budget {
            max_cost: Some(Usd::from_dollars(1.0)),
            ..Budget::unlimited()
        };
        let at = |d: f64| Usage {
            cost: Usd::from_dollars(d),
            ..Usage::default()
        };
        assert!(budget.check_projection(&at(1.19)).is_none());
        assert_eq!(budget.check_projection(&at(1.21)).unwrap().limit, BudgetLimit::Cost);
    }

    #[test]
    fn tracker_records_then_checks() {
        let t = BudgetTracker::new(
            Budget {
                max_tokens: Some(100),
                ..Budget::unlimited()
            },
            Usage::default(),
        );
        let tokens = TokenUsage {
            prompt_tokens: 60,
            completion_tokens: 30,
        };
        assert!(t.record_llm(&tokens, Usd::ZERO).is_ok());
        assert!(t.record_llm(&tokens, Usd::ZERO).is_err());
        assert_eq!(t.snapshot().total_tokens(), 180);
    }
}
