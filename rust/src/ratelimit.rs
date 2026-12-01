//! Per-actor token-bucket rate limiting (P1). Protects the single writer and
//! the LLM budget from a runaway or malicious client.

use std::collections::HashMap;
use std::sync::Mutex;

#[derive(Debug, Clone)]
struct Bucket {
    tokens: f64,
    last_ms: i64,
}

#[derive(Debug)]
pub struct RateLimiter {
    capacity: f64,
    refill_per_ms: f64,
    buckets: Mutex<HashMap<String, Bucket>>,
}

impl RateLimiter {
    /// `per_minute` requests per actor; burst up to `per_minute` (one minute of
    /// credit). `per_minute == 0` disables limiting.
    pub fn new(per_minute: u32) -> Self {
        Self {
            capacity: per_minute as f64,
            refill_per_ms: per_minute as f64 / 60_000.0,
            buckets: Mutex::new(HashMap::new()),
        }
    }

    pub fn disabled() -> Self {
        Self::new(0)
    }

    /// Returns true if the request is allowed (and consumes one token).
    pub fn allow(&self, actor: &str, now_ms: i64) -> bool {
        if self.capacity <= 0.0 {
            return true;
        }
        let mut buckets = self.buckets.lock().unwrap_or_else(|p| p.into_inner());
        let bucket = buckets.entry(actor.to_string()).or_insert(Bucket {
            tokens: self.capacity,
            last_ms: now_ms,
        });
        let elapsed = (now_ms - bucket.last_ms).max(0) as f64;
        bucket.tokens = (bucket.tokens + elapsed * self.refill_per_ms).min(self.capacity);
        bucket.last_ms = now_ms;
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// Per-scope storage quota check (P1). Returns true if the scope is under its
/// record cap. `max_records == 0` disables the quota.
pub fn under_scope_quota(
    conn: &rusqlite::Connection,
    scope_type: &str,
    scope_id: &str,
    max_records: i64,
) -> crate::error::Result<bool> {
    if max_records <= 0 {
        return Ok(true);
    }
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM memory_record WHERE scope_type=?1 AND scope_id=?2 \
         AND status NOT IN ('tombstoned')",
        rusqlite::params![scope_type, scope_id],
        |row| row.get(0),
    )?;
    Ok(count < max_records)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_bucket_limits_and_refills() {
        let rl = RateLimiter::new(60); // 1/sec
        let t0 = 1_000_000;
        // Burst up to capacity.
        for _ in 0..60 {
            assert!(rl.allow("a", t0));
        }
        assert!(!rl.allow("a", t0), "bucket exhausted");
        // After 1s, one token refills.
        assert!(rl.allow("a", t0 + 1000));
        assert!(!rl.allow("a", t0 + 1000));
        // Different actor has its own bucket.
        assert!(rl.allow("b", t0));
    }

    #[test]
    fn disabled_always_allows() {
        let rl = RateLimiter::disabled();
        for _ in 0..1000 {
            assert!(rl.allow("a", 0));
        }
    }
}
