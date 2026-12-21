//! Liveness that reflects the consumer: unhealthy when no queue receive has succeeded lately.

use std::sync::Mutex;
use std::time::{Duration, Instant};

pub struct Health {
    started: Instant,
    last_ok: Mutex<Option<Instant>>,
    max_age: Duration,
}

impl Health {
    /// `max_age` is both the startup grace period and how stale the last successful receive may be.
    pub fn new(max_age: Duration) -> Health {
        Health { started: Instant::now(), last_ok: Mutex::new(None), max_age }
    }

    pub fn record_ok(&self) {
        *self.last_ok.lock().unwrap() = Some(Instant::now());
    }

    pub fn healthy(&self, now: Instant) -> bool {
        let since = self.last_ok.lock().unwrap().unwrap_or(self.started);
        now.saturating_duration_since(since) <= self.max_age
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grace_then_stale_then_recovered() {
        let h = Health::new(Duration::from_secs(300));
        let t0 = Instant::now();
        assert!(h.healthy(t0 + Duration::from_secs(299)), "within the startup grace");
        assert!(!h.healthy(t0 + Duration::from_secs(301)), "never received, grace over");
        h.record_ok();
        assert!(h.healthy(Instant::now() + Duration::from_secs(10)));
        assert!(!h.healthy(Instant::now() + Duration::from_secs(400)), "last receive too old");
    }
}
