//! SQLite storage for usage records, child links, per-conversation state (naming, the person's
//! star) and the windows in which records
//! may have been lost. Attribution happens on read: a child's records roll into its parent from
//! the moment the link is stored, whichever arrived first.
//!
//! Tables (counts and ids only, never prompt, reply, tool-argument or title text; every text
//! value is checked against an id charset and [`crate::MAX_NAME_LEN`] before it is stored):
//! - `usage(session, model, input, output, cache_read, cache_write, at, response_id, partial)`
//! - `children(parent, child, agent)`: one parent per child (the first link wins), no cycles
//! - `meta(context, manual_name, named_turns, starred)` (`starred` since meter 0.1.3; additive, so still version 1)
//! - `gaps(at, n)`: `n` records known lost around `at`
//! - `unlinked(parent)`: a child of `parent` whose link delegate-mcp couldn't report, so its
//!   usage is missing from `parent`'s total (the summary is `partial`)
//! - `runs(id, started, heartbeat)`: meter's own up-intervals; between one run's last heartbeat
//!   and the next run's start meter was down, and any record sent then is lost
//!
//! The schema version is kept in SQLite's `user_version`; a database from a newer meter is
//! refused rather than misread. A table added with `CREATE TABLE IF NOT EXISTS` (as `unlinked`
//! was) doesn't change the version: an older meter opens the file and ignores the table.

use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use anyhow::{Context, Result, anyhow, bail, ensure};
use rusqlite::{Connection, OptionalExtension, params};

use crate::{
    ChildLine, Meta, MetaUpdate, ModelLine, Prices, Summary, UsageRecord, is_agent_name, is_id, is_model_name,
    is_response_id, naming_session,
};

/// The schema this build writes and reads (SQLite `user_version`). `meta.starred` (meter 0.1.3)
/// is additive with a default, so it didn't change the version: meter 0.1.2 opens the file and
/// ignores the column.
pub const SCHEMA_VERSION: i64 = 1;

/// meter 0.1.3 marked its files 2 for nothing more than `meta.starred`: such a file is taken back
/// to 1 (so a rollback to 0.1.2 still opens it), and only when it is exactly that.
const STARRED_ONLY_VERSION: i64 = 2;

/// Each token count is clamped to this at record time (about 1.1e12), so sums over billions of
/// records can't overflow SQLite's 64-bit integers.
pub const MAX_COUNT: u64 = 1 << 40;

/// Default slack around the activity window when checking gaps: gateway and meter clocks, and the
/// gateway's export delay, can put a lost record's gap a little after the last stored record.
pub const DEFAULT_GAP_SLACK_SECS: i64 = 120;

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
CREATE TABLE IF NOT EXISTS unlinked (
    parent TEXT NOT NULL PRIMARY KEY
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
    slack: i64,
}

/// A token count as stored: clamped to [`MAX_COUNT`].
fn count(v: u64) -> i64 {
    v.min(MAX_COUNT) as i64
}

/// Brings an older schema (or the version-1 tables `SCHEMA` just created) up to
/// [`SCHEMA_VERSION`]. Each step checks the table itself, so it is safe to run on any version.
fn migrate(conn: &Connection) -> Result<()> {
    let has_starred = conn.prepare("SELECT 1 FROM pragma_table_info('meta') WHERE name = 'starred'")?.exists([])?;
    if !has_starred {
        conn.execute_batch("ALTER TABLE meta ADD COLUMN starred INTEGER NOT NULL DEFAULT 0")?;
    }
    Ok(())
}

/// Whether the file holds exactly the version-1 tables, with `meta.starred` added.
fn is_v1_with_starred(conn: &Connection) -> Result<bool> {
    let known = ["usage", "children", "meta", "gaps", "unlinked", "runs"];
    let mut tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    tables.sort();
    if tables.iter().any(|t| !known.contains(&t.as_str())) {
        return Ok(false);
    }
    let mut meta: Vec<String> = conn
        .prepare("SELECT name FROM pragma_table_info('meta')")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    meta.sort();
    Ok(meta == ["context", "manual_name", "named_turns", "starred"])
}

/// A conversation context: lowercased, and a plain id.
fn context_id(context: &str) -> Result<String> {
    let c = context.to_lowercase();
    ensure!(is_id(&c), "not a conversation id");
    Ok(c)
}

/// A record's session: a plain id or `naming:<id>`, lowercased.
fn session_key(session: &str) -> Result<String> {
    let s = session.to_lowercase();
    let ok = match s.strip_prefix("naming:") {
        Some(ctx) => is_id(ctx),
        None => is_id(&s),
    };
    ensure!(ok, "not a session id or naming:<id>");
    Ok(s)
}

impl Store {
    /// Opens (creating if needed) the database at `path`. The parent directory must exist. Fails
    /// on a file that isn't a meter database or is from a newer schema.
    pub fn open(path: &Path) -> Result<Store> {
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        let init = || -> Result<()> {
            conn.busy_timeout(std::time::Duration::from_secs(5))?;
            let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            if version == STARRED_ONLY_VERSION {
                ensure!(
                    is_v1_with_starred(&conn)?,
                    "schema version {version} isn't meter 0.1.3's (version 1 plus meta.starred)"
                );
            } else if version > SCHEMA_VERSION {
                bail!("schema version {version} is newer than this meter's {SCHEMA_VERSION}");
            }
            conn.pragma_update(None, "journal_mode", "WAL")?;
            conn.execute_batch(SCHEMA)?;
            migrate(&conn)?;
            conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            Ok(())
        };
        init().with_context(|| format!("opening the meter database {}", path.display()))?;
        Ok(Store { conn: Mutex::new(conn), slack: DEFAULT_GAP_SLACK_SECS })
    }

    /// Sets the slack (seconds) added on both sides of a conversation's activity window when
    /// checking gaps (default [`DEFAULT_GAP_SLACK_SECS`]).
    pub fn with_gap_slack(mut self, secs: i64) -> Store {
        self.slack = secs.max(0);
        self
    }

    fn conn(&self) -> Result<MutexGuard<'_, Connection>> {
        self.conn.lock().map_err(|_| anyhow!("meter store lock poisoned"))
    }

    /// Stores one call's usage.
    ///
    /// The session is lowercased and must be a plain id or `naming:<id>`; the response id, when
    /// present, must be a non-empty id. A model name that isn't an id is stored as `unknown`
    /// (its tokens still count, unpriced). Counts are clamped to [`MAX_COUNT`]. A record whose
    /// response id is already stored is ignored (precaution: the gateway shouldn't send one
    /// twice), except that a complete record replaces a partial one.
    pub fn record(&self, r: &UsageRecord) -> Result<()> {
        let session = session_key(&r.session)?;
        if let Some(id) = &r.response_id {
            ensure!(is_response_id(id), "response id must be None or a non-empty id");
        }
        let model = if is_model_name(&r.model) { r.model.as_str() } else { "unknown" };
        self.conn()?.execute(
            "INSERT INTO usage
             (session, model, input, output, cache_read, cache_write, at, response_id, partial)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(response_id) DO UPDATE SET
                 session = excluded.session, model = excluded.model, input = excluded.input,
                 output = excluded.output, cache_read = excluded.cache_read,
                 cache_write = excluded.cache_write, at = excluded.at, partial = 0
             WHERE usage.partial = 1 AND excluded.partial = 0",
            params![
                session,
                model,
                count(r.input),
                count(r.output),
                count(r.cache_read),
                count(r.cache_write),
                r.at,
                r.response_id,
                r.partial,
            ],
        )?;
        Ok(())
    }

    /// Records that `child` is a delegated conversation of `parent`, with `agent`. Ids are
    /// lowercased plain ids (no `naming:`). A child has one parent: a later link for the same
    /// child is ignored. A link to itself or to one of `parent`'s ancestors is refused.
    pub fn link_child(&self, parent: &str, child: &str, agent: &str) -> Result<()> {
        let (parent, child) = (context_id(parent)?, context_id(child)?);
        ensure!(is_agent_name(agent), "not an agent name");
        ensure!(parent != child, "a conversation can't be its own child");
        let conn = self.conn()?;
        let cycle: bool = conn.query_row(
            "WITH RECURSIVE up(id) AS (
                 SELECT ?1
                 UNION
                 SELECT c.parent FROM children c JOIN up ON c.child = up.id
             )
             SELECT EXISTS (SELECT 1 FROM up WHERE id = ?2)",
            params![parent, child],
            |r| r.get(0),
        )?;
        ensure!(!cycle, "the child is already an ancestor of the parent");
        conn.execute(
            "INSERT OR IGNORE INTO children (parent, child, agent) VALUES (?1, ?2, ?3)",
            params![parent, child, agent],
        )?;
        Ok(())
    }

    /// Notes that a child of `parent` was started but its link couldn't be stored, so its usage
    /// is missing: `parent`'s summary (and every ancestor's that counts it) is then `partial`.
    pub fn mark_unlinked(&self, parent: &str) -> Result<()> {
        let parent = context_id(parent)?;
        self.conn()?.execute("INSERT OR IGNORE INTO unlinked (parent) VALUES (?1)", [parent])?;
        Ok(())
    }

    /// Notes that `n` records were lost at about `at` (Unix seconds). Conversations active around
    /// then get [`Summary::gaps`].
    pub fn note_gap(&self, at: i64, n: u64) -> Result<()> {
        if n > 0 {
            self.conn()?.execute("INSERT INTO gaps (at, n) VALUES (?1, ?2)", params![at, count(n)])?;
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
    /// its naming.
    ///
    /// `activity` holds other times (Unix seconds) the conversation was known to be active, e.g.
    /// kagent's session `updated_at` for it and its children. The activity window is the span of
    /// the stored records' times and these, widened by the gap slack on both sides;
    /// [`Summary::gaps`] is set when a noted gap or a meter down-window falls inside it. So a lost
    /// last call, or a conversation with no records at all but kagent activity in a down-window,
    /// is flagged; a conversation with neither records nor activity is not.
    pub fn summary_with_activity(&self, context: &str, prices: &Prices, activity: &[i64]) -> Result<Summary> {
        self.summary_of(context, prices, activity, &|_| true)
    }

    /// The delegated descendants of `context` (children, their children, …) as `(context, agent)`,
    /// in link order.
    pub fn descendants(&self, context: &str) -> Result<Vec<(String, String)>> {
        let ctx = context_id(context)?;
        let conn = self.conn()?;
        descendants(&conn, &ctx)
    }

    /// [`Store::summary_with_activity`] counting only the descendants for which `keep(context)`
    /// holds: a descendant left out contributes nothing (no line, tokens, cost, window or flags).
    /// The caller keeps only descendants it verified belong to the asking person.
    pub fn summary_of(
        &self,
        context: &str,
        prices: &Prices,
        activity: &[i64],
        keep: &dyn Fn(&str) -> bool,
    ) -> Result<Summary> {
        let ctx = context_id(context)?;
        let conn = self.conn()?;

        let descendants: Vec<(String, String)> =
            descendants(&conn, &ctx)?.into_iter().filter(|(c, _)| keep(c)).collect();

        let naming = naming_session(&ctx);
        let mut window: Option<(i64, i64)> = None;
        let mut widen = |at: i64| {
            window = Some(window.map_or((at, at), |(lo, hi)| (lo.min(at), hi.max(at))));
        };
        let mut partial = false;
        for c in std::iter::once(&ctx).chain(descendants.iter().map(|d| &d.0)) {
            let marked: bool =
                conn.query_row("SELECT EXISTS (SELECT 1 FROM unlinked WHERE parent = ?1)", [c], |r| r.get(0))?;
            partial |= marked;
        }
        let mut recorded = false;
        for session in std::iter::once(&ctx).chain(descendants.iter().map(|d| &d.0)).chain([&naming]) {
            let (n, lo, hi, p): (i64, Option<i64>, Option<i64>, Option<bool>) = conn.query_row(
                "SELECT COUNT(*), MIN(at), MAX(at),
                        MAX(partial OR cache_read + cache_write > input)
                 FROM usage WHERE session = ?1",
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
                let (lo, hi) = (lo.saturating_sub(self.slack), hi.saturating_add(self.slack));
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

        let all = || models.iter().chain(children.iter().flat_map(|c| &c.models)).chain(naming.iter());
        let total_cost_usd = all().map(|m| m.cost_usd).sum();
        let unpriced = all().any(|m| !m.price_known);
        Ok(Summary { models, children, naming, total_cost_usd, gaps, partial, unpriced, recorded })
    }

    /// The state of `context` (default when none is stored).
    pub fn meta(&self, context: &str) -> Result<Meta> {
        let ctx = context_id(context)?;
        read_meta(&*self.conn()?, &ctx)
    }

    /// The state of each of `contexts`, in order (default when none is stored). Fails on any
    /// context that isn't an id.
    pub fn metas(&self, contexts: &[String]) -> Result<Vec<(String, Meta)>> {
        let ids = contexts.iter().map(|c| context_id(c)).collect::<Result<Vec<_>>>()?;
        let conn = self.conn()?;
        ids.into_iter().map(|c| Ok((c.clone(), read_meta(&conn, &c)?))).collect()
    }

    /// Sets the fields `u` names on `context`'s state, keeping the others (defaults for a
    /// conversation with none stored). One statement, so concurrent writes of different fields
    /// can't undo each other.
    pub fn update_meta(&self, context: &str, u: &MetaUpdate) -> Result<()> {
        let ctx = context_id(context)?;
        self.conn()?.execute(
            "INSERT INTO meta (context, manual_name, named_turns, starred)
                 VALUES (?1, COALESCE(?2, 0), COALESCE(?3, 0), COALESCE(?4, 0))
             ON CONFLICT(context) DO UPDATE SET manual_name = COALESCE(?2, manual_name),
                                                named_turns = COALESCE(?3, named_turns),
                                                starred = COALESCE(?4, starred)",
            params![ctx, u.manual_name, u.named_turns, u.starred],
        )?;
        Ok(())
    }
}

fn read_meta(conn: &Connection, ctx: &str) -> Result<Meta> {
    let m = conn
        .query_row("SELECT manual_name, named_turns, starred FROM meta WHERE context = ?1", [ctx], |r| {
            Ok(Meta { manual_name: r.get(0)?, named_turns: r.get(1)?, starred: r.get(2)? })
        })
        .optional()?;
    Ok(m.unwrap_or_default())
}

/// `ctx`'s descendants `(context, agent)` in link order.
fn descendants(conn: &Connection, ctx: &str) -> Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare_cached(
        "WITH RECURSIVE d(child, agent, ord) AS (
                 SELECT child, agent, rowid FROM children WHERE parent = ?1
                 UNION
                 SELECT c.child, c.agent, c.rowid FROM children c JOIN d ON c.parent = d.child
             )
             SELECT child, agent FROM d WHERE child != ?1 ORDER BY ord",
    )?;
    let d: Vec<(String, String)> =
        stmt.query_map([ctx], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    Ok(d)
}

/// One session's usage per model, priced. Uncached input is computed per record and then summed.
fn lines(conn: &Connection, session: &str, prices: &Prices) -> Result<Vec<ModelLine>> {
    let mut stmt = conn.prepare_cached(
        "SELECT model, COUNT(*), SUM(input), SUM(output), SUM(cache_read), SUM(cache_write),
                SUM(MAX(input - cache_read - cache_write, 0))
         FROM usage WHERE session = ?1 GROUP BY model ORDER BY model",
    )?;
    let rows = stmt.query_map([session], |r| {
        let n = |i| r.get::<_, i64>(i).map(|v| v.max(0) as u64);
        let line = ModelLine {
            model: r.get(0)?,
            requests: n(1)?,
            input: n(2)?,
            output: n(3)?,
            cache_read: n(4)?,
            cache_write: n(5)?,
            cost_usd: 0.0,
            price_known: false,
        };
        Ok((line, n(6)?))
    })?;
    rows.map(|row| {
        let (mut m, uncached) = row?;
        if let Some(p) = prices.get(&m.model) {
            m.cost_usd = p.cost(uncached, m.output, m.cache_read, m.cache_write);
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
    use crate::{Meta, MetaUpdate, Prices, UsageRecord};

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
    fn an_unlinked_child_makes_the_summary_partial() {
        let (_d, s) = store();
        s.record(&rec("p", "claude-sonnet-5", 10, 1, 1)).unwrap();
        assert!(!s.summary("p", &prices()).unwrap().partial);
        s.mark_unlinked("P").unwrap();
        s.mark_unlinked("p").unwrap();
        let sum = s.summary("p", &prices()).unwrap();
        assert!(sum.partial, "a child whose link was lost isn't counted");
        // A marked descendant makes its ancestors partial too, unless it is left out.
        s.link_child("g", "p", "coder").unwrap();
        assert!(s.summary("g", &prices()).unwrap().partial);
        assert!(!s.summary_of("g", &prices(), &[], &|_| false).unwrap().partial);
        assert!(s.mark_unlinked("naming:p").is_err());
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
        // A link that would close a cycle is refused.
        assert!(s.link_child("g", "p", "loop").is_err());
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
        let m = Meta { manual_name: true, named_turns: 2, starred: true };
        s.update_meta("ABC", &m.into()).unwrap();
        assert_eq!(s.meta("abc").unwrap(), m);
        let m2 = Meta { manual_name: false, named_turns: 1, starred: false };
        s.update_meta("abc", &m2.into()).unwrap();
        assert_eq!(s.meta("abc").unwrap(), m2);
    }

    #[test]
    fn meta_updates_leave_fields_they_omit() {
        let (_d, s) = store();
        let star = |on| MetaUpdate { starred: Some(on), ..MetaUpdate::default() };
        // Starring a conversation meter has no notes on yet.
        s.update_meta("abc", &star(true)).unwrap();
        assert_eq!(s.meta("abc").unwrap(), Meta { starred: true, ..Meta::default() });
        // A naming write (no `starred`) keeps the star.
        s.update_meta("abc", &MetaUpdate { manual_name: Some(true), named_turns: Some(2), starred: None }).unwrap();
        assert_eq!(s.meta("abc").unwrap(), Meta { manual_name: true, named_turns: 2, starred: true });
        // Unstarring keeps the naming state.
        s.update_meta("abc", &star(false)).unwrap();
        assert_eq!(s.meta("abc").unwrap(), Meta { manual_name: true, named_turns: 2, starred: false });
        // An empty update changes nothing.
        s.update_meta("abc", &MetaUpdate::default()).unwrap();
        assert_eq!(s.meta("abc").unwrap(), Meta { manual_name: true, named_turns: 2, starred: false });
    }

    #[test]
    fn metas_reads_several() {
        let (_d, s) = store();
        s.update_meta("a", &MetaUpdate { starred: Some(true), ..MetaUpdate::default() }).unwrap();
        let got = s.metas(&["a".into(), "b".into()]).unwrap();
        assert_eq!(got, vec![("a".into(), Meta { starred: true, ..Meta::default() }), ("b".into(), Meta::default())]);
        assert!(s.metas(&["not an id".into()]).is_err());
    }

    #[test]
    fn a_version_1_database_is_migrated_unstarred() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("meter.db");
        {
            // meter 0.1.2's meta table, with a conversation named by hand.
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE meta (context TEXT NOT NULL PRIMARY KEY, manual_name INTEGER NOT NULL,
                                    named_turns INTEGER NOT NULL);
                 INSERT INTO meta VALUES ('abc', 1, 2);
                 PRAGMA user_version = 1;",
            )
            .unwrap();
        }
        let s = Store::open(&path).unwrap();
        assert_eq!(s.meta("abc").unwrap(), Meta { manual_name: true, named_turns: 2, starred: false });
        s.update_meta("abc", &MetaUpdate { starred: Some(true), ..MetaUpdate::default() }).unwrap();
        assert_eq!(s.meta("abc").unwrap(), Meta { manual_name: true, named_turns: 2, starred: true });
        drop(s);
        // Opening it again doesn't migrate twice.
        let s = Store::open(&path).unwrap();
        assert!(s.meta("abc").unwrap().starred);
        drop(s);
        let conn = rusqlite::Connection::open(&path).unwrap();
        let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        // `starred` is additive (default 0): the version stays 1, so meter 0.1.2 can still open it.
        assert_eq!(SCHEMA_VERSION, 1);
    }

    fn version_of(path: &std::path::Path) -> i64 {
        rusqlite::Connection::open(path).unwrap().query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn a_fresh_database_is_version_1_with_starred() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("meter.db");
        let s = Store::open(&path).unwrap();
        s.update_meta("abc", &MetaUpdate { starred: Some(true), ..MetaUpdate::default() }).unwrap();
        assert!(s.meta("abc").unwrap().starred);
        drop(s);
        assert_eq!(version_of(&path), 1);
    }

    #[test]
    fn meter_0_1_3s_version_2_is_taken_back_to_1() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("meter.db");
        {
            let s = Store::open(&path).unwrap();
            s.update_meta("abc", &MetaUpdate { manual_name: Some(true), named_turns: Some(2), starred: Some(true) })
                .unwrap();
        }
        // What meter 0.1.3 left: the same tables, marked 2.
        rusqlite::Connection::open(&path).unwrap().pragma_update(None, "user_version", 2).unwrap();
        let s = Store::open(&path).unwrap();
        assert_eq!(s.meta("abc").unwrap(), Meta { manual_name: true, named_turns: 2, starred: true });
        drop(s);
        assert_eq!(version_of(&path), 1, "so a rollback to 0.1.2 opens it");
        // meter 0.1.2's own write still works on the table with `starred`, and keeps the star.
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "INSERT INTO meta (context, manual_name, named_turns) VALUES ('abc', 0, 1)
             ON CONFLICT(context) DO UPDATE SET manual_name = excluded.manual_name,
                                                named_turns = excluded.named_turns",
            [],
        )
        .unwrap();
        drop(conn);
        let s = Store::open(&path).unwrap();
        assert_eq!(s.meta("abc").unwrap(), Meta { manual_name: false, named_turns: 1, starred: true });
    }

    #[test]
    fn a_version_2_that_is_not_0_1_3s_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        // Version 2 without the starred column.
        let path = dir.path().join("a.db");
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE meta (context TEXT NOT NULL PRIMARY KEY, manual_name INTEGER NOT NULL,
                                    named_turns INTEGER NOT NULL);
                 PRAGMA user_version = 2;",
            )
            .unwrap();
        assert!(Store::open(&path).is_err());
        assert_eq!(version_of(&path), 2, "left as it was");
        // Version 2 with a table meter doesn't know.
        let path = dir.path().join("b.db");
        drop(Store::open(&path).unwrap());
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE later (x INTEGER); PRAGMA user_version = 2;").unwrap();
        drop(conn);
        assert!(Store::open(&path).is_err());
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
        // Ends more than the slack (120 s) before the down-window.
        s.record(&rec("before", "claude-sonnet-5", 1, 1, 10)).unwrap();
        s.record(&rec("before", "claude-sonnet-5", 1, 1, 50)).unwrap();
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
                "meta.context",
                "unlinked.parent"
            ]
        );
    }

    #[test]
    fn text_values_are_ids_not_free_text() {
        let (_d, s) = store();
        let prose = "Please summarise my mail from Alice about the merger";
        // Sessions: a plain id or naming:<id>, nothing else.
        for bad in ["", "a b", "naming:", "naming:a b", "actor/kagent/session-x", prose, &"a".repeat(129)] {
            assert!(s.record(&rec(bad, "claude-sonnet-5", 1, 1, 1)).is_err(), "{bad:?}");
        }
        // Response ids: absent is None, never "".
        let mut r = rec("abc", "claude-sonnet-5", 1, 1, 1);
        for bad in ["", "msg 1", prose] {
            r.response_id = Some(bad.into());
            assert!(s.record(&r).is_err(), "{bad:?}");
        }
        // A model name that isn't an id is stored as "unknown", so its tokens still count.
        s.record(&rec("abc", prose, 5, 1, 1)).unwrap();
        let sum = s.summary("abc", &prices()).unwrap();
        assert_eq!(sum.models[0].model, "unknown");
        assert_eq!(sum.models[0].input, 5);
        // Agents are ids.
        assert!(s.link_child("abc", "def", prose).is_err());
        assert!(s.link_child("abc", "def", &"a".repeat(129)).is_err());
        s.link_child("abc", "def", "kagent/coder").unwrap();
        // Contexts too.
        assert!(s.summary(prose, &prices()).is_err());
        assert!(s.update_meta(prose, &MetaUpdate::default()).is_err());
        assert!(s.meta("naming:abc").is_err());
    }

    #[test]
    fn link_child_refuses_self_cycles_and_naming() {
        let (_d, s) = store();
        assert!(s.link_child("a", "A", "coder").is_err());
        s.link_child("a", "b", "coder").unwrap();
        s.link_child("b", "c", "coder").unwrap();
        assert!(s.link_child("c", "a", "coder").is_err());
        assert!(s.link_child("b", "a", "coder").is_err());
        assert!(s.link_child("naming:a", "x", "coder").is_err());
        assert!(s.link_child("a", "naming:x", "coder").is_err());
        // A second parent for the same child is ignored, not an error.
        s.link_child("z", "b", "coder").unwrap();
        assert!(s.summary("z", &prices()).unwrap().children.is_empty());
    }

    #[test]
    fn lost_last_call_flags_gap() {
        let (_d, s) = store();
        s.record(&rec("abc", "claude-sonnet-5", 1, 1, 100)).unwrap();
        s.record(&rec("abc", "claude-sonnet-5", 1, 1, 200)).unwrap();
        // The call after 200 was lost; its gap is noted at 300, within the slack.
        s.note_gap(300, 1).unwrap();
        assert!(s.summary("abc", &prices()).unwrap().gaps);
        // Without slack, kagent's later activity time still catches it.
        let dir = tempfile::tempdir().unwrap();
        let s0 = Store::open(&dir.path().join("m.db")).unwrap().with_gap_slack(0);
        s0.record(&rec("abc", "claude-sonnet-5", 1, 1, 100)).unwrap();
        s0.record(&rec("abc", "claude-sonnet-5", 1, 1, 200)).unwrap();
        s0.note_gap(300, 1).unwrap();
        assert!(!s0.summary("abc", &prices()).unwrap().gaps);
        assert!(s0.summary_with_activity("abc", &prices(), &[310]).unwrap().gaps);
    }

    #[test]
    fn zero_records_with_activity_in_down_window_flags_gap() {
        let (_d, s) = store();
        let run1 = s.begin_run(0).unwrap();
        s.heartbeat(run1, 300).unwrap();
        s.begin_run(700).unwrap();
        let sum = s.summary_with_activity("lost", &prices(), &[500]).unwrap();
        assert!(sum.gaps && !sum.recorded);
        assert!(!s.summary_with_activity("lost", &prices(), &[1000]).unwrap().gaps);
    }

    #[test]
    fn no_gap_no_flag() {
        let (_d, s) = store();
        let run = s.begin_run(0).unwrap();
        s.heartbeat(run, 5000).unwrap();
        s.record(&rec("abc", "claude-sonnet-5", 1, 1, 100)).unwrap();
        s.record(&rec("abc", "claude-sonnet-5", 1, 1, 4000)).unwrap();
        assert!(!s.summary_with_activity("abc", &prices(), &[4500]).unwrap().gaps);
    }

    #[test]
    fn unpriced_model_marks_total_incomplete() {
        let (_d, s) = store();
        s.record(&rec("abc", "claude-sonnet-5", 1_000_000, 0, 1)).unwrap();
        assert!(!s.summary("abc", &prices()).unwrap().unpriced);
        s.record(&rec("abc", "mystery-model", 1_000_000, 0, 2)).unwrap();
        let sum = s.summary("abc", &prices()).unwrap();
        assert!(sum.unpriced);
        assert!((sum.total_cost_usd - 3.0).abs() < 1e-9);
        // An unpriced child or naming line counts too.
        s.record(&rec("c", "mystery-model", 1, 1, 1)).unwrap();
        s.link_child("p", "c", "coder").unwrap();
        assert!(s.summary("p", &prices()).unwrap().unpriced);
        s.record(&rec("naming:q", "mystery-model", 1, 1, 1)).unwrap();
        assert!(s.summary("q", &prices()).unwrap().unpriced);
    }

    #[test]
    fn uncached_input_is_per_record_and_malformed_marks_partial() {
        let (_d, s) = store();
        s.record(&rec("abc", "claude-sonnet-5", 1_000_000, 0, 1)).unwrap();
        let mut bad = rec("abc", "claude-sonnet-5", 0, 0, 2);
        bad.cache_read = 1_000_000; // cache larger than the total input: malformed
        s.record(&bad).unwrap();
        let sum = s.summary("abc", &prices()).unwrap();
        // 1M uncached × 3.0 + 1M cache read × 0.3 (summing first would give 0 uncached: 0.3).
        assert!((sum.models[0].cost_usd - 3.3).abs() < 1e-9, "{}", sum.models[0].cost_usd);
        assert!(sum.partial);
    }

    #[test]
    fn huge_counts_are_clamped() {
        let (_d, s) = store();
        let mut r = rec("abc", "claude-sonnet-5", u64::MAX, u64::MAX, 1);
        r.cache_read = u64::MAX;
        r.cache_write = u64::MAX;
        s.record(&r).unwrap();
        s.record(&r).unwrap();
        let m = &s.summary("abc", &prices()).unwrap().models[0];
        assert_eq!(m.input, 2 * MAX_COUNT);
        assert_eq!(m.output, 2 * MAX_COUNT);
        assert!(m.cost_usd.is_finite());
    }

    #[test]
    fn complete_record_replaces_partial_with_same_id() {
        let (_d, s) = store();
        let mut partial = rec("abc", "claude-sonnet-5", 100, 1, 1);
        partial.response_id = Some("msg_1".into());
        partial.partial = true;
        let mut complete = partial.clone();
        complete.output = 50;
        complete.partial = false;
        s.record(&partial).unwrap();
        s.record(&complete).unwrap();
        let sum = s.summary("abc", &prices()).unwrap();
        assert_eq!((sum.models[0].requests, sum.models[0].output, sum.partial), (1, 50, false));
        // A later partial copy doesn't replace the complete one.
        s.record(&partial).unwrap();
        let sum = s.summary("abc", &prices()).unwrap();
        assert_eq!((sum.models[0].requests, sum.models[0].output, sum.partial), (1, 50, false));
    }

    #[test]
    fn open_fails_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let junk = dir.path().join("junk.db");
        std::fs::write(&junk, vec![0x5a; 8192]).unwrap();
        assert!(Store::open(&junk).is_err());
        assert!(Store::open(&dir.path().join("missing/dir/meter.db")).is_err());
    }

    #[test]
    fn schema_version_is_checked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("meter.db");
        drop(Store::open(&path).unwrap());
        let conn = rusqlite::Connection::open(&path).unwrap();
        let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        conn.pragma_update(None, "user_version", 3).unwrap();
        drop(conn);
        assert!(Store::open(&path).is_err());
    }
}
