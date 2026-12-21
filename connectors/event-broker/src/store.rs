//! SQLite storage for events. `time_ms` is the event's `time` as UTC unix milliseconds (events
//! carry offsets like `-06:00`, so the string never orders them); `received_ms` is when the broker
//! stored it, and is what pruning goes by.

use std::fmt;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use events::CloudEvent;
use rusqlite::{Connection, OptionalExtension, params};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 200;
const KEEP: Duration = Duration::from_secs(30 * 86_400);

/// The caller's query was unusable (the HTTP layer answers 400).
#[derive(Debug)]
pub struct BadRequest(pub String);

impl fmt::Display for BadRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BadRequest {}

pub struct Store {
    // Never held across an await: every method is synchronous.
    conn: Mutex<Connection>,
}

fn unix_ms(t: SystemTime) -> i64 {
    t.duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

fn rfc3339_ms(s: &str) -> Option<i64> {
    let t = OffsetDateTime::parse(s, &Rfc3339).ok()?;
    i64::try_from(t.unix_timestamp_nanos() / 1_000_000).ok()
}

impl Store {
    pub fn open(path: &Path) -> Result<Store> {
        let conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS events (
                id TEXT PRIMARY KEY,
                time_ms INTEGER NOT NULL,
                received_ms INTEGER NOT NULL,
                type TEXT NOT NULL,
                json TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS events_time ON events(time_ms);",
        )
        .context("create schema")?;
        Ok(Store { conn: Mutex::new(conn) })
    }

    fn conn(&self) -> Result<std::sync::MutexGuard<'_, Connection>> {
        self.conn.lock().map_err(|_| anyhow::anyhow!("store lock poisoned"))
    }

    /// Stores `e`; false if an event with that id was already there.
    pub fn insert(&self, e: &CloudEvent) -> Result<bool> {
        self.insert_at(e, unix_ms(SystemTime::now()))
    }

    pub(crate) fn insert_at(&self, e: &CloudEvent, received_ms: i64) -> Result<bool> {
        let time_ms = rfc3339_ms(&e.time).ok_or_else(|| anyhow::anyhow!("event time is not RFC 3339"))?;
        let json = serde_json::to_string(e)?;
        let n = self.conn()?.execute(
            "INSERT OR IGNORE INTO events (id, time_ms, received_ms, type, json) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![e.id, time_ms, received_ms, e.r#type, json],
        )?;
        Ok(n == 1)
    }

    /// Newest first (by UTC time, then id). `since` is RFC 3339: only events strictly after it.
    /// `limit` 0 means 50; more than 200 is 200.
    pub fn list(&self, since: Option<&str>, r#type: Option<&str>, limit: usize) -> Result<Vec<CloudEvent>> {
        let since_ms = match since {
            Some(s) => Some(rfc3339_ms(s).ok_or_else(|| BadRequest("since must be an RFC 3339 time".into()))?),
            None => None,
        };
        let limit = if limit == 0 { DEFAULT_LIMIT } else { limit.min(MAX_LIMIT) };
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT json FROM events WHERE (?1 IS NULL OR time_ms > ?1) AND (?2 IS NULL OR type = ?2)
             ORDER BY time_ms DESC, id DESC LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![since_ms, r#type, limit as i64], |r| r.get::<_, String>(0))?;
        rows.map(|j| Ok(serde_json::from_str(&j?)?)).collect()
    }

    pub fn get(&self, id: &str) -> Result<Option<CloudEvent>> {
        let json: Option<String> =
            self.conn()?.query_row("SELECT json FROM events WHERE id = ?1", params![id], |r| r.get(0)).optional()?;
        json.map(|j| Ok(serde_json::from_str(&j)?)).transpose()
    }

    /// Drops events received more than 30 days before `now`; returns how many.
    pub fn prune(&self, now: SystemTime) -> Result<usize> {
        let cutoff = unix_ms(now - KEEP);
        Ok(self.conn()?.execute("DELETE FROM events WHERE received_ms < ?1", params![cutoff])?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use events::CloudEvent;
    use std::time::{Duration, SystemTime};

    pub fn ev(delivery: &str, kind_obj: &str, time: &str) -> CloudEvent {
        let mut e = CloudEvent::new("linear", delivery, "linear://org/o".into(), kind_obj, "created", time.into());
        e.data.title = Some("t".into());
        e
    }
    fn store() -> (tempfile::TempDir, Store) {
        let d = tempfile::tempdir().unwrap();
        let s = Store::open(&d.path().join("e.db")).unwrap();
        (d, s)
    }

    #[test]
    fn duplicate_id_is_stored_once() {
        let (_d, s) = store();
        let e = ev("a", "issue", "2026-12-21T10:00:00Z");
        assert!(s.insert(&e).unwrap());
        assert!(!s.insert(&e).unwrap());
        assert_eq!(s.list(None, None, 50).unwrap().len(), 1);
        assert_eq!(s.get("linear:a").unwrap(), Some(e));
        assert_eq!(s.get("linear:zz").unwrap(), None);
    }

    #[test]
    fn list_is_newest_first_by_utc_time_and_filters() {
        let (_d, s) = store();
        // 10:00 -06:00 is 16:00Z, later than 12:00Z although it sorts earlier as a string.
        s.insert(&ev("a", "issue", "2026-12-21T12:00:00Z")).unwrap();
        s.insert(&ev("b", "comment", "2026-12-21T10:00:00-06:00")).unwrap();
        s.insert(&ev("c", "issue", "2026-12-21T09:00:00Z")).unwrap();
        let ids = |v: Vec<CloudEvent>| v.into_iter().map(|e| e.id).collect::<Vec<_>>();
        assert_eq!(ids(s.list(None, None, 50).unwrap()), ["linear:b", "linear:a", "linear:c"]);
        assert_eq!(ids(s.list(None, Some("dev.botabot.linear.issue.created"), 50).unwrap()), ["linear:a", "linear:c"]);
        assert_eq!(ids(s.list(Some("2026-12-21T12:00:00Z"), None, 50).unwrap()), ["linear:b"]);
        assert_eq!(ids(s.list(Some("2026-12-21T05:00:00-06:00"), None, 50).unwrap()), ["linear:b", "linear:a"]);
        assert_eq!(ids(s.list(None, None, 1).unwrap()), ["linear:b"]);
        assert!(s.list(Some("yesterday"), None, 50).unwrap_err().is::<BadRequest>());
    }

    #[test]
    fn limit_zero_is_default_and_large_is_capped() {
        let (_d, s) = store();
        for i in 0..250 {
            s.insert(&ev(&format!("e{i}"), "issue", "2026-12-21T10:00:00Z")).unwrap();
        }
        assert_eq!(s.list(None, None, 0).unwrap().len(), 50);
        assert_eq!(s.list(None, None, 999).unwrap().len(), 200);
    }

    #[test]
    fn prune_drops_older_than_30_days_by_received_time() {
        let (_d, s) = store();
        let now = SystemTime::now();
        let ms = |t: SystemTime| t.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_millis() as i64;
        let day = Duration::from_secs(86_400);
        // An ancient event that only just arrived survives; a recent event received long ago goes.
        s.insert_at(&ev("old", "issue", "2020-01-01T00:00:00Z"), ms(now)).unwrap();
        s.insert_at(&ev("stale", "issue", "2026-12-21T00:00:00Z"), ms(now - 31 * day)).unwrap();
        s.insert_at(&ev("fresh", "issue", "2026-12-21T00:00:00Z"), ms(now - 29 * day)).unwrap();
        assert_eq!(s.prune(now).unwrap(), 1);
        assert!(s.get("linear:stale").unwrap().is_none());
        assert!(s.get("linear:old").unwrap().is_some() && s.get("linear:fresh").unwrap().is_some());
    }
}
