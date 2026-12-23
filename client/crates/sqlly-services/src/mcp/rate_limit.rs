use std::sync::Mutex;
use std::time::{Duration, Instant};

pub struct TokenBucket {
    capacity: u32,
    tokens: f64,
    refill_per_sec: f64,
    last: Instant,
}

impl TokenBucket {
    pub fn per_minute(n: u32) -> Self {
        Self {
            capacity: n,
            tokens: n as f64,
            refill_per_sec: n as f64 / 60.0,
            last: Instant::now(),
        }
    }

    pub fn try_take(&mut self, now: Instant) -> Result<(), Duration> {
        self.try_take_n(1, now)
    }

    pub fn try_take_n(&mut self, n: u32, now: Instant) -> Result<(), Duration> {
        let cost = n.max(1) as f64;
        if self.capacity == 0 {
            return Err(Duration::from_secs(3600));
        }
        let elapsed = now.duration_since(self.last).as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.refill_per_sec).min(self.capacity as f64);
        self.last = now;
        // Clamp effective cost to capacity so a single call can still run once
        // the bucket is full even when capacity < n.
        let effective_cost = cost.min(self.capacity as f64);
        if self.tokens < effective_cost {
            let needed = effective_cost - self.tokens;
            let wait_secs = needed / self.refill_per_sec;
            return Err(Duration::from_secs_f64(wait_secs));
        }
        self.tokens -= effective_cost;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateClass {
    Query,
    Write,
    Ddl,
}

impl RateClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Query => "query",
            Self::Write => "write",
            Self::Ddl => "ddl",
        }
    }
}

/// Format a machine-parsable rate-limit refusal message carrying the wait
/// duration in milliseconds and the bucket class.
pub fn format_rate_limited(wait: Duration, class: RateClass) -> String {
    let ms = (wait.as_millis() as u64).max(1);
    format!("rate_limited: retry_after_ms={ms} class={}", class.as_str())
}

/// Extract `retry_after_ms` from a message produced by [`format_rate_limited`].
pub fn parse_retry_after_ms(message: &str) -> Option<u64> {
    let rest = message.strip_prefix("rate_limited:")?;
    for token in rest.split_whitespace() {
        if let Some(value) = token.strip_prefix("retry_after_ms=") {
            return value.parse::<u64>().ok();
        }
    }
    None
}

pub struct RateLimiter {
    pub queries: Mutex<TokenBucket>,
    pub writes: Mutex<TokenBucket>,
    pub ddl: Mutex<TokenBucket>,
}

impl RateLimiter {
    pub fn from_policy(p: &crate::mcp::policy::McpPolicy) -> Self {
        Self {
            queries: Mutex::new(TokenBucket::per_minute(p.max_queries_per_minute)),
            writes: Mutex::new(TokenBucket::per_minute(p.max_writes_per_minute)),
            ddl: Mutex::new(TokenBucket::per_minute(p.max_ddl_per_minute)),
        }
    }

    pub fn check(&self, class: RateClass, now: Instant) -> Result<(), Duration> {
        self.check_n(class, 1, now)
    }

    pub fn check_n(&self, class: RateClass, n: u32, now: Instant) -> Result<(), Duration> {
        match class {
            RateClass::Query => self.queries.lock().unwrap().try_take_n(n, now),
            RateClass::Write => self.writes.lock().unwrap().try_take_n(n, now),
            RateClass::Ddl => self.ddl.lock().unwrap().try_take_n(n, now),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::policy::McpPolicy;

    #[test]
    fn bucket_allows_capacity_then_refuses() {
        let mut bucket = TokenBucket::per_minute(2);
        let now = Instant::now();
        assert!(bucket.try_take(now).is_ok());
        assert!(bucket.try_take(now).is_ok());
        assert!(bucket.try_take(now).is_err());
    }

    #[test]
    fn bucket_refills_over_time() {
        let mut bucket = TokenBucket::per_minute(60);
        let start = Instant::now();
        for _ in 0..60 {
            assert!(bucket.try_take(start).is_ok());
        }
        assert!(bucket.try_take(start).is_err());
        let later = start + Duration::from_secs(30);
        for _ in 0..30 {
            assert!(bucket.try_take(later).is_ok());
        }
    }

    #[test]
    fn zero_capacity_always_refuses() {
        let mut bucket = TokenBucket::per_minute(0);
        let now = Instant::now();
        assert!(bucket.try_take(now).is_err());
        let later = now + Duration::from_secs(60);
        assert!(bucket.try_take(later).is_err());
    }

    #[test]
    fn limiter_classes_are_independent() {
        let policy = McpPolicy {
            max_queries_per_minute: 1,
            max_writes_per_minute: 1,
            max_ddl_per_minute: 0,
            ..Default::default()
        };
        let limiter = RateLimiter::from_policy(&policy);
        let now = Instant::now();
        assert!(limiter.check(RateClass::Query, now).is_ok());
        assert!(limiter.check(RateClass::Query, now).is_err());
        assert!(limiter.check(RateClass::Write, now).is_ok());
        assert!(limiter.check(RateClass::Ddl, now).is_err());
    }

    #[test]
    fn parse_retry_after_round_trips() {
        let msg = format_rate_limited(Duration::from_millis(2_500), RateClass::Query);
        assert_eq!(msg, "rate_limited: retry_after_ms=2500 class=query");
        assert_eq!(parse_retry_after_ms(&msg), Some(2_500));
        assert_eq!(parse_retry_after_ms("refused: something else"), None);
    }

    #[test]
    fn try_take_n_consumes_multiple_tokens() {
        let mut bucket = TokenBucket::per_minute(10);
        let now = Instant::now();
        assert!(bucket.try_take_n(5, now).is_ok());
        assert!(bucket.try_take_n(5, now).is_ok());
        assert!(bucket.try_take_n(1, now).is_err());
    }
}
