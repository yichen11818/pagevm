//! Token-bucket rate limiter enforced at edge gateway auth & API endpoints.

pub const ERR_RATE_LIMIT: &str = "ERR_RATE_LIMIT_4291";

pub struct TokenBucket {
    pub capacity: f64,
    pub tokens: f64,
    pub refill_per_sec: f64,
    pub last_tick_ms: u64,
}

impl TokenBucket {
    pub fn new(capacity: f64, refill_per_sec: f64, now_ms: u64) -> Self {
        Self {
            capacity,
            tokens: capacity,
            refill_per_sec,
            last_tick_ms: now_ms,
        }
    }

    pub fn try_acquire(&mut self, cost: f64, now_ms: u64) -> Result<(), (&'static str, u64)> {
        let elapsed_s = now_ms.saturating_sub(self.last_tick_ms) as f64 / 1000.0;
        self.tokens = (self.tokens + elapsed_s * self.refill_per_sec).min(self.capacity);
        self.last_tick_ms = now_ms;

        if self.tokens >= cost {
            self.tokens -= cost;
            Ok(())
        } else {
            let missing = cost - self.tokens;
            let retry_after_ms = ((missing / self.refill_per_sec) * 1000.0).ceil() as u64;
            Err((ERR_RATE_LIMIT, retry_after_ms.max(50)))
        }
    }
}
