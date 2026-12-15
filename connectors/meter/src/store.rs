//! SQLite storage for usage records, child links, naming state and the windows in which records
//! may have been lost. Attribution happens on read: a child's records roll into its parent from
//! the moment the link is stored, whichever arrived first.
//!
//! Tables (counts and ids only, never prompt, reply, tool-argument or title text):
//! - `usage(session, model, input, output, cache_read, cache_write, at, response_id, partial)`
//! - `children(parent, child, agent)`: one parent per child (the first link wins)
//! - `meta(context, manual_name, named_turns)`
//! - `gaps(at, n)`: `n` records known lost around `at`
//! - `runs(id, started, heartbeat)`: meter's own up-intervals; between one run's last heartbeat
//!   and the next run's start meter was down, and any record sent then is lost

use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use anyhow::{Context, Result, anyhow};
use rusqlite::{Connection, OptionalExtension, params};

use crate::{ChildLine, Meta, ModelLine, Prices, Summary, UsageRecord, naming_session};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS usage (
    session TEXT NOT NULL,
    model TEXT NOT NULL,
    input INTEGER NOT NULL,
    output INTEGER NOT NULL,
    cache_read INTEGER NOT NULL,
    cache_write INTEGER NOT NULL,
    at INTEGER NOT NULL,
    response_id TEXT UNIQUE,
    partial INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS usage_session ON usage(session);
CREATE TABLE IF NOT EXISTS children (
    parent TEXT NOT NULL,
    child TEXT NOT NULL PRIMARY KEY,
    agent TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS children_parent ON children(parent);
CREATE TABLE IF NOT EXISTS meta (
    context TEXT NOT NULL PRIMARY KEY,
    manual_name INTEGER NOT NULL,
    named_turns INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS gaps (
    at INTEGER NOT NULL,
    n INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS runs (
    id INTEGER PRIMARY KEY,
    started INTEGER NOT NULL,
    heartbeat INTEGER NOT NULL
);
";

/// The usage store. Cheap to share (`Arc<Store>`): every method takes `&self` and serialises on
/// one connection.
pub struct Store {
    conn: Mutex<Connection>,
}

fn int(v: u64) -> Result<i64> {
    i64::try_from(v).map_err(|_| anyhow!("token count {v} out of range"))
}

impl Store {
    /// Opens (creating if needed) the database at `path`.
    pub fn open(path: &Path) -> Result<Store> {
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.execute_batch(SCHEMA).context("creating the meter schema")?;
        Ok(Store { conn: Mutex::new(conn) })
    }

    fn conn(&self) -> Result<MutexGuard<'_, Connection>> {
        self.conn.lock().map_err(|_| anyhow!("meter store lock poisoned"))
    }

    /// Stores one call's usage. The session is lowercased. A record whose `response_id` is
    /// already stored is ignored (the gateway shouldn't send one twice; this is a precaution).
    pub fn record(&self, r: &UsageRecord) -> Result<()> {
        self.conn()?.execute(
            "INSERT OR IGNORE INTO usage
             (session, model, input, output, cache_read, cache_write, at, response_id, partial)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                r.session.to_lowercase(),
                r.model,
                int(r.input)?,
                int(r.output)?,
                int(r.cache_read)?,
                int(r.cache_write)?,
                r.at,
                r.response_id,
                r.partial,
            ],
        )?;
        Ok(())
    }

    /// Records that `child` is a delegated conversation of `parent`, with `agent`. Ids are
    /// lowercased. A child has one parent: a later link for the same child is ignored.
    pub fn link_child(&self, parent: &str, child: &str, agent: &str) -> Result<()> {
        let (parent, child) = (parent.to_lowercase(), child.to_lowercase());
        if parent == child {
            return Ok(());
        }
        self.conn()?.execute(
            "INSERT OR IGNORE INTO children (parent, child, agent) VALUES (?1, ?2, ?3)",
            params![parent, child, agent],
        )?;
        Ok(())
    }

    /// Notes that `n` records were lost at about `at` (Unix seconds). Conversations active around
    /// then get [`Summary::gaps`].
    pub fn note_gap(&self, at: i64, n: u64) -> Result<()> {
        if n > 0 {
            self.conn()?.execute("INSERT INTO gaps (at, n) VALUES (?1, ?2)", params![at, int(n)?])?;
        }
        Ok(())
    }

    /// Starts a meter run at `now`; returns its id for [`Store::heartbeat`]. The time between the
    /// previous run's last heartbeat and `now` is a down-window.
    pub fn begin_run(&self, now: i64) -> Result<i64> {
        let conn = self.conn()?;
        conn.execute("INSERT INTO runs (started, heartbeat) VALUES (?1, ?1)", params![now])?;
        Ok(conn.last_insert_rowid())
    }

    /// Notes that run `run` is still up at `now`.
    pub fn heartbeat(&self, run: i64, now: i64) -> Result<()> {
        self.conn()?.execute("UPDATE runs SET heartbeat = MAX(heartbeat, ?2) WHERE id = ?1", params![run, now])?;
        Ok(())
    }

    /// What `context` used: [`Store::summary_with_activity`] with no outside activity.
    pub fn summary(&self, context: &str, prices: &Prices) -> Result<Summary> {
        self.summary_with_activity(context, prices, &[])
    }

    /// What `context` used: its own records, every descendant's (by the links stored now) and
    /// its naming. `activity` holds other times (Unix seconds) the conversation was known to be
    /// active, e.g. kagent's session `updated_at`; with the records' own times they make the
    /// activity window that [`Summary::gaps`] is checked against.
    pub fn summary_with_activity(&self, context: &str, prices: &Prices, activity: &[i64]) -> Result<Summary> {
        let ctx = context.to_lowercase();
        let conn = self.conn()?;

        let mut stmt = conn.prepare_cached(
            "WITH RECURSIVE d(child, agent, ord) AS (
                 SELECT child, agent, rowid FROM children WHERE parent = ?1
                 UNION
                 SELECT c.child, c.agent, c.rowid FROM children c JOIN d ON c.parent = d.child
             )
             SELECT child, agent FROM d WHERE child != ?1 ORDER BY ord",
        )?;
        let descendants: Vec<(String, String)> =
            stmt.query_map([&ctx], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
        drop(stmt);

        let naming = naming_session(&ctx);
        let mut window: Option<(i64, i64)> = None;
        let mut widen = |at: i64| {
            window = Some(window.map_or((at, at), |(lo, hi)| (lo.min(at), hi.max(at))));
        };
        let mut partial = false;
        let mut recorded = false;
        for session in std::iter::once(&ctx).chain(descendants.iter().map(|d| &d.0)).chain([&naming]) {
            let (n, lo, hi, p): (i64, Option<i64>, Option<i64>, Option<bool>) = conn.query_row(
                "SELECT COUNT(*), MIN(at), MAX(at), MAX(partial) FROM usage WHERE session = ?1",
                [session],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?;
            if n > 0 {
                recorded = true;
                partial |= p.unwrap_or(false);
                lo.into_iter().chain(hi).for_each(&mut widen);
            }
        }
        activity.iter().copied().for_each(&mut widen);

        let gaps = match window {
            None => false,
            Some((lo, hi)) => {
                let lost: bool = conn.query_row(
                    "SELECT EXISTS (SELECT 1 FROM gaps WHERE at BETWEEN ?1 AND ?2)
                         OR EXISTS (SELECT 1 FROM runs r
                                    JOIN runs nx ON nx.id = (SELECT MIN(id) FROM runs WHERE id > r.id)
                                    WHERE r.heartbeat < ?2 AND nx.started > ?1)",
                    params![lo, hi],
                    |r| r.get(0),
                )?;
                lost
            }
        };

        let models = lines(&conn, &ctx, prices)?;
        let children = descendants
            .into_iter()
            .map(|(context, agent)| Ok(ChildLine { models: lines(&conn, &context, prices)?, agent, context }))
            .collect::<Result<Vec<_>>>()?;
        let naming = merge(lines(&conn, &naming, prices)?);

        let total_cost_usd =
            models.iter().chain(children.iter().flat_map(|c| &c.models)).chain(naming.iter()).map(|m| m.cost_usd).sum();
        Ok(Summary { models, children, naming, total_cost_usd, gaps, partial, recorded })
    }

    /// The naming state of `context` (default when none is stored).
    pub fn meta(&self, context: &str) -> Result<Meta> {
        let m = self
            .conn()?
            .query_row("SELECT manual_name, named_turns FROM meta WHERE context = ?1", [context.to_lowercase()], |r| {
                Ok(Meta { manual_name: r.get(0)?, named_turns: r.get(1)? })
            })
            .optional()?;
        Ok(m.unwrap_or_default())
    }

    /// Replaces the naming state of `context`.
    pub fn set_meta(&self, context: &str, m: &Meta) -> Result<()> {
        self.conn()?.execute(
            "INSERT INTO meta (context, manual_name, named_turns) VALUES (?1, ?2, ?3)
             ON CONFLICT(context) DO UPDATE SET manual_name = excluded.manual_name,
                                                named_turns = excluded.named_turns",
            params![context.to_lowercase(), m.manual_name, m.named_turns],
        )?;
        Ok(())
    }
}

/// One session's usage per model, priced.
fn lines(conn: &Connection, session: &str, prices: &Prices) -> Result<Vec<ModelLine>> {
    let mut stmt = conn.prepare_cached(
        "SELECT model, COUNT(*), SUM(input), SUM(output), SUM(cache_read), SUM(cache_write)
         FROM usage WHERE session = ?1 GROUP BY model ORDER BY model",
    )?;
    let rows = stmt.query_map([session], |r| {
        let n = |i| r.get::<_, i64>(i).map(|v| v.max(0) as u64);
        Ok(ModelLine {
            model: r.get(0)?,
            requests: n(1)?,
            input: n(2)?,
            output: n(3)?,
            cache_read: n(4)?,
            cache_write: n(5)?,
            cost_usd: 0.0,
            price_known: false,
        })
    })?;
    rows.map(|row| {
        let mut m = row?;
        if let Some(p) = prices.get(&m.model) {
            m.cost_usd = p.cost(m.input, m.output, m.cache_read, m.cache_write);
            m.price_known = true;
        }
        Ok(m)
    })
    .collect()
}

/// Sums lines into one (the naming line). Several models are named together, `a, b`; the cost is
/// known only if every model's is.
fn merge(lines: Vec<ModelLine>) -> Option<ModelLine> {
    lines.into_iter().reduce(|a, b| ModelLine {
        model: format!("{}, {}", a.model, b.model),
        requests: a.requests + b.requests,
        input: a.input + b.input,
        output: a.output + b.output,
        cache_read: a.cache_read + b.cache_read,
        cache_write: a.cache_write + b.cache_write,
        cost_usd: a.cost_usd + b.cost_usd,
        price_known: a.price_known && b.price_known,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Meta, Prices, UsageRecord};

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(&dir.path().join("meter.db")).unwrap();
        (dir, s)
    }

    fn rec(session: &str, model: &str, input: u64, output: u64, at: i64) -> UsageRecord {
        UsageRecord {
            session: session.into(),
            model: model.into(),
            input,
            output,
            cache_read: 0,
            cache_write: 0,
            at,
            response_id: None,
            partial: false,
        }
    }

    fn prices() -> Prices {
        Prices::from_toml_str(
            r#"
            [models."claude-sonnet-5"]
            input = 3.0
            output = 15.0
            cache_read = 0.3
            cache_write = 3.75
            [models."claude-haiku-5-5"]
            input = 1.0
            output = 5.0
            cache_read = 0.1
            cache_write = 1.25
            "#,
        )
        .unwrap()
    }

    #[test]
    fn records_sum_per_model() {
        let (_d, s) = store();
        s.record(&rec("abc", "claude-sonnet-5", 100, 10, 1)).unwrap();
        s.record(&rec("abc", "claude-sonnet-5", 200, 20, 2)).unwrap();
        let sum = s.summary("abc", &prices()).unwrap();
        assert_eq!(sum.models.len(), 1);
        let m = &sum.models[0];
        assert_eq!((m.requests, m.input, m.output), (2, 300, 30));
        assert!(sum.recorded);
    }

    #[test]
    fn children_roll_into_parent() {
        let (_d, s) = store();
        s.record(&rec("p", "claude-sonnet-5", 1_000_000, 0, 1)).unwrap();
        s.record(&rec("c", "claude-haiku-5-5", 1_000_000, 0, 2)).unwrap();
        s.link_child("p", "c", "coder").unwrap();
        let sum = s.summary("p", &prices()).unwrap();
        assert_eq!(sum.models.len(), 1);
        assert_eq!(sum.children.len(), 1);
        assert_eq!(sum.children[0].agent, "coder");
        assert_eq!(sum.children[0].context, "c");
        assert_eq!(sum.children[0].models[0].input, 1_000_000);
        assert!((sum.total_cost_usd - 4.0).abs() < 1e-9);
    }

    #[test]
    fn grandchildren_roll_up_and_cycles_terminate() {
        let (_d, s) = store();
        s.record(&rec("g", "claude-sonnet-5", 1_000_000, 0, 3)).unwrap();
        s.link_child("p", "c", "coder").unwrap();
        s.link_child("c", "g", "mail").unwrap();
        s.link_child("g", "p", "loop").unwrap();
        let sum = s.summary("p", &prices()).unwrap();
        let ctxs: Vec<_> = sum.children.iter().map(|c| c.context.as_str()).collect();
        assert_eq!(ctxs, ["c", "g"]);
        assert!((sum.total_cost_usd - 3.0).abs() < 1e-9);
    }

    #[test]
    fn late_child_mapping_rolls_up() {
        let (_d, s) = store();
        s.record(&rec("c", "claude-sonnet-5", 1_000_000, 0, 2)).unwrap();
        assert!(!s.summary("p", &prices()).unwrap().recorded);
        s.link_child("p", "c", "coder").unwrap();
        let sum = s.summary("p", &prices()).unwrap();
        assert!(sum.recorded);
        assert_eq!(sum.children[0].models[0].requests, 1);
        assert!((sum.total_cost_usd - 3.0).abs() < 1e-9);
    }

    #[test]
    fn case_insensitive_sessions() {
        let (_d, s) = store();
        s.record(&rec("ABC", "claude-sonnet-5", 1, 1, 1)).unwrap();
        s.record(&rec("abc", "claude-sonnet-5", 1, 1, 2)).unwrap();
        s.link_child("ABC", "DEF", "coder").unwrap();
        s.record(&rec("def", "claude-sonnet-5", 1, 1, 3)).unwrap();
        let sum = s.summary("aBc", &prices()).unwrap();
        assert_eq!(sum.models[0].requests, 2);
        assert_eq!(sum.children[0].context, "def");
        assert_eq!(sum.children[0].models[0].requests, 1);
    }

    #[test]
    fn naming_is_separate() {
        let (_d, s) = store();
        s.record(&rec("abc", "claude-sonnet-5", 1_000_000, 0, 1)).unwrap();
        s.record(&rec("naming:ABC", "claude-haiku-5-5", 1_000_000, 0, 2)).unwrap();
        let sum = s.summary("abc", &prices()).unwrap();
        assert_eq!(sum.models.len(), 1);
        assert_eq!(sum.models[0].model, "claude-sonnet-5");
        let n = sum.naming.as_ref().unwrap();
        assert_eq!((n.model.as_str(), n.requests, n.input), ("claude-haiku-5-5", 1, 1_000_000));
        // The total includes naming.
        assert!((sum.total_cost_usd - 4.0).abs() < 1e-9);
        // Naming alone still counts as recorded.
        s.record(&rec("naming:xyz", "claude-haiku-5-5", 1, 1, 1)).unwrap();
        let x = s.summary("xyz", &prices()).unwrap();
        assert!(x.recorded && x.models.is_empty() && x.naming.is_some());
    }

    #[test]
    fn cost_from_prices() {
        let (_d, s) = store();
        s.record(&rec("abc", "claude-sonnet-5", 1_000_000, 0, 1)).unwrap();
        let sum = s.summary("abc", &prices()).unwrap();
        assert!((sum.models[0].cost_usd - 3.0).abs() < 1e-9);
        assert!(sum.models[0].price_known);
        assert!((sum.total_cost_usd - 3.0).abs() < 1e-9);
    }

    #[test]
    fn cache_tokens_priced_separately() {
        let (_d, s) = store();
        // input is the gateway's total: 1M uncached + 2M cache read + 1M cache write.
        let mut r = rec("abc", "claude-sonnet-5", 4_000_000, 1_000_000, 1);
        r.cache_read = 2_000_000;
        r.cache_write = 1_000_000;
        s.record(&r).unwrap();
        let m = &s.summary("abc", &prices()).unwrap().models[0];
        assert_eq!((m.input, m.cache_read, m.cache_write), (4_000_000, 2_000_000, 1_000_000));
        // 1×3.0 + 2×0.3 + 1×3.75 + 1×15.0
        assert!((m.cost_usd - 22.35).abs() < 1e-9, "{}", m.cost_usd);
    }

    #[test]
    fn unknown_model_cost_zero_flagged() {
        let (_d, s) = store();
        s.record(&rec("abc", "mystery-model", 1_000_000, 1_000_000, 1)).unwrap();
        let sum = s.summary("abc", &prices()).unwrap();
        assert_eq!(sum.models[0].cost_usd, 0.0);
        assert!(!sum.models[0].price_known);
        assert_eq!(sum.models[0].input, 1_000_000);
        assert_eq!(sum.total_cost_usd, 0.0);
    }

    #[test]
    fn empty_context_not_recorded() {
        let (_d, s) = store();
        let sum = s.summary("nothing", &prices()).unwrap();
        assert!(!sum.recorded);
        assert!(sum.models.is_empty() && sum.children.is_empty() && sum.naming.is_none());
        assert_eq!(sum.total_cost_usd, 0.0);
        assert!(!sum.gaps && !sum.partial);
    }

    #[test]
    fn meta_roundtrip() {
        let (_d, s) = store();
        assert_eq!(s.meta("abc").unwrap(), Meta::default());
        let m = Meta { manual_name: true, named_turns: 2 };
        s.set_meta("ABC", &m).unwrap();
        assert_eq!(s.meta("abc").unwrap(), m);
        let m2 = Meta { manual_name: false, named_turns: 1 };
        s.set_meta("abc", &m2).unwrap();
        assert_eq!(s.meta("abc").unwrap(), m2);
    }

    #[test]
    fn duplicate_response_id_counted_once() {
        let (_d, s) = store();
        let mut r = rec("abc", "claude-sonnet-5", 10, 1, 1);
        r.response_id = Some("msg_1".into());
        s.record(&r).unwrap();
        s.record(&r).unwrap();
        s.record(&rec("abc", "claude-sonnet-5", 10, 1, 2)).unwrap();
        s.record(&rec("abc", "claude-sonnet-5", 10, 1, 3)).unwrap();
        assert_eq!(s.summary("abc", &prices()).unwrap().models[0].requests, 3);
    }

    #[test]
    fn partial_record_kept_and_flagged() {
        let (_d, s) = store();
        let mut r = rec("abc", "claude-sonnet-5", 10, 1, 1);
        r.partial = true;
        s.record(&r).unwrap();
        s.record(&rec("other", "claude-sonnet-5", 10, 1, 1)).unwrap();
        let sum = s.summary("abc", &prices()).unwrap();
        assert!(sum.partial && sum.recorded);
        assert_eq!(sum.models[0].requests, 1);
        assert!(!s.summary("other", &prices()).unwrap().partial);
    }

    #[test]
    fn gaps_are_per_conversation() {
        let (_d, s) = store();
        s.record(&rec("early", "claude-sonnet-5", 1, 1, 100)).unwrap();
        s.record(&rec("early", "claude-sonnet-5", 1, 1, 200)).unwrap();
        s.record(&rec("late", "claude-sonnet-5", 1, 1, 1000)).unwrap();
        s.record(&rec("late", "claude-sonnet-5", 1, 1, 2000)).unwrap();
        s.note_gap(1500, 3).unwrap();
        assert!(!s.summary("early", &prices()).unwrap().gaps);
        assert!(s.summary("late", &prices()).unwrap().gaps);
        // A conversation with no records has no window: no gap.
        assert!(!s.summary("none", &prices()).unwrap().gaps);
        // Kagent activity outside the record window widens it.
        assert!(s.summary_with_activity("early", &prices(), &[1600]).unwrap().gaps);
        assert!(s.summary_with_activity("none", &prices(), &[1400, 1600]).unwrap().gaps);
    }

    #[test]
    fn child_activity_extends_parent_window() {
        let (_d, s) = store();
        s.record(&rec("p", "claude-sonnet-5", 1, 1, 100)).unwrap();
        s.record(&rec("c", "claude-sonnet-5", 1, 1, 900)).unwrap();
        s.link_child("p", "c", "coder").unwrap();
        s.note_gap(500, 1).unwrap();
        assert!(s.summary("p", &prices()).unwrap().gaps);
    }

    #[test]
    fn meter_down_windows_flag_overlapping_conversations() {
        let (_d, s) = store();
        let run1 = s.begin_run(0).unwrap();
        s.heartbeat(run1, 300).unwrap();
        // Down from 300 (last heartbeat) to 700 (next start).
        let run2 = s.begin_run(700).unwrap();
        s.heartbeat(run2, 2000).unwrap();
        s.record(&rec("before", "claude-sonnet-5", 1, 1, 100)).unwrap();
        s.record(&rec("before", "claude-sonnet-5", 1, 1, 200)).unwrap();
        s.record(&rec("across", "claude-sonnet-5", 1, 1, 250)).unwrap();
        s.record(&rec("across", "claude-sonnet-5", 1, 1, 800)).unwrap();
        s.record(&rec("after", "claude-sonnet-5", 1, 1, 900)).unwrap();
        assert!(!s.summary("before", &prices()).unwrap().gaps);
        assert!(s.summary("across", &prices()).unwrap().gaps);
        assert!(!s.summary("after", &prices()).unwrap().gaps);
        // Activity known from kagent inside the down window flags it.
        assert!(s.summary_with_activity("after", &prices(), &[500]).unwrap().gaps);
    }

    #[test]
    fn store_reopens_with_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("meter.db");
        {
            let s = Store::open(&path).unwrap();
            s.record(&rec("abc", "claude-sonnet-5", 1, 1, 1)).unwrap();
        }
        let s = Store::open(&path).unwrap();
        assert!(s.summary("abc", &prices()).unwrap().recorded);
    }

    #[test]
    fn stores_counts_and_ids_only() {
        let (dir, s) = store();
        s.record(&rec("abc", "claude-sonnet-5", 1, 1, 1)).unwrap();
        drop(s);
        let conn = rusqlite::Connection::open(dir.path().join("meter.db")).unwrap();
        let mut stmt = conn
            .prepare("SELECT m.name, p.name, p.type FROM sqlite_master m JOIN pragma_table_info(m.name) p WHERE m.type = 'table'")
            .unwrap();
        let cols: Vec<(String, String, String)> =
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(Result::unwrap).collect();
        let text: Vec<String> = cols.iter().filter(|c| c.2 == "TEXT").map(|c| format!("{}.{}", c.0, c.1)).collect();
        assert_eq!(
            text,
            [
                "usage.session",
                "usage.model",
                "usage.response_id",
                "children.parent",
                "children.child",
                "children.agent",
                "meta.context"
            ]
        );
    }
}
