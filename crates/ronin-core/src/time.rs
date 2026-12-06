use chrono::{DateTime, SubsecRound, Utc};

/// The current time, truncated to milliseconds. Every store Ronin targets keeps milliseconds
/// exactly, and audit hashes cover timestamps, so finer precision would break the chain on reload.
pub fn now() -> DateTime<Utc> {
    Utc::now().trunc_subsecs(3)
}
