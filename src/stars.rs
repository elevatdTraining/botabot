//! Starred conversations: a star puts a conversation in the sidebar's Starred section. It lives in
//! meter's per-conversation [`kagent::Meta`] (`starred`), on the conversation's lead context, so it
//! follows the person to other devices.
//!
//! The rules here are plain functions and a small state ([`Stars`]); the fleet runs the network
//! calls off the UI thread. A toggle shows at once and is put back if meter doesn't take it; every
//! answer is checked against the account it was asked for, so a sign-out (or someone else signing
//! in) drops it.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use crate::backend::kagent;
use crate::backend::{BackendKind, SessionConfig};

/// Ids per `GET /conversation-meta?ids=` (meter's `MAX_META_IDS`).
pub const BATCH: usize = 50;

/// Batch reads sent back to back when loading; any more wait [`SPACING`] each. The gateway allows
/// a person 60 meta reads a minute with a burst of 20, which naming shares: 5 at once, then 40 a
/// minute, leaves naming room even for thousands of conversations.
pub const BURST: usize = 5;
pub const SPACING: Duration = Duration::from_millis(1500);

/// The note shown when meter didn't take a star or unstar.
pub const NOT_SAVED: &str = "Couldn't save the star; it's back as it was.";

/// Where a conversation's star lives: the first member's kagent context, lowercased. None for a
/// conversation that can't be starred: a read-only view of another agent's work, a local (not
/// kagent) session, or one kagent hasn't given a context yet.
pub fn star_context<'a>(members: impl IntoIterator<Item = &'a SessionConfig>) -> Option<String> {
    let mut lead = None;
    for c in members {
        if c.read_only || c.backend != BackendKind::Kagent {
            return None;
        }
        if lead.is_none() {
            lead = c.resume.as_deref().map(str::trim).filter(|r| !r.is_empty()).map(str::to_ascii_lowercase);
        }
    }
    lead
}

/// The sidebar's order: starred conversations first, then the rest, each in the order given.
pub fn starred_first(leads: &[usize], starred: impl Fn(usize) -> bool) -> Vec<usize> {
    let (mut first, rest): (Vec<usize>, Vec<usize>) = leads.iter().partition(|&&i| starred(i));
    first.extend(rest);
    first
}

/// How to read the stars of `ids`: one read per [`BATCH`] ids, each with the wait before it (none
/// for the first [`BURST`], [`SPACING`] after that). The caller waits on a timer, never a thread.
pub fn batches(ids: &[String]) -> Vec<(Duration, Vec<String>)> {
    ids.chunks(BATCH)
        .enumerate()
        .map(|(n, chunk)| (if n < BURST { Duration::ZERO } else { SPACING }, chunk.to_vec()))
        .collect()
}

/// Which of `ids` (at most [`BATCH`]) are starred, from meter.
pub fn read_batch(kagent_url: &str, token: Option<&str>, ids: &[String]) -> anyhow::Result<HashSet<String>> {
    Ok(kagent::metas(kagent_url, token, ids)?.into_iter().filter(|(_, m)| m.starred).map(|(id, _)| id).collect())
}

/// For whom, and when, something was asked: an answer is taken only for the same account, and
/// a load never undoes a toggle made after it started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ticket {
    generation: u64,
    account: u64,
    seq: u64,
}

/// A star or unstar on its way to meter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Toggle {
    pub ctx: String,
    pub on: bool,
    ticket: Ticket,
}

/// The stars the app knows, for one account.
#[derive(Default)]
pub struct Stars {
    starred: HashSet<String>,
    /// Bumped on every account change.
    generation: u64,
    /// The account epoch ([`crate::auth::account_epoch`]) these stars belong to.
    account: u64,
    /// Counts toggles; `last[ctx]` is the number of the latest toggle of `ctx`.
    seq: u64,
    last: HashMap<String, u64>,
    /// Shown quietly in the sidebar when a toggle didn't save.
    pub note: Option<(String, std::time::Instant)>,
}

impl Stars {
    pub fn new(account: u64) -> Stars {
        Stars { account, ..Stars::default() }
    }

    /// Signed out, or someone signed in: forget every star and drop whatever is on its way.
    pub fn reset(&mut self, account: u64) {
        *self = Stars { generation: self.generation + 1, account, seq: self.seq, ..Stars::default() };
    }

    pub fn is_starred(&self, ctx: &str) -> bool {
        self.starred.contains(ctx)
    }

    pub fn ticket(&self) -> Ticket {
        Ticket { generation: self.generation, account: self.account, seq: self.seq }
    }

    fn current(&self, t: Ticket, epoch_now: u64) -> bool {
        t.generation == self.generation && t.account == self.account && epoch_now == self.account
    }

    /// A load asked (with `t`) about `asked` came back with the starred ones. Taken only for the
    /// same account, and not for a conversation toggled since. Whether it was taken.
    pub fn loaded(&mut self, t: Ticket, epoch_now: u64, starred: &HashSet<String>, asked: &[String]) -> bool {
        if !self.current(t, epoch_now) {
            return false;
        }
        for id in asked {
            if self.last.get(id).is_some_and(|&n| n > t.seq) {
                continue;
            }
            if starred.contains(id) {
                self.starred.insert(id.clone());
            } else {
                self.starred.remove(id);
            }
        }
        true
    }

    /// Stars `ctx` (or unstars it) at once; the returned toggle goes to meter.
    pub fn toggle(&mut self, ctx: &str) -> Toggle {
        self.seq += 1;
        self.last.insert(ctx.to_owned(), self.seq);
        let on = !self.starred.contains(ctx);
        if on {
            self.starred.insert(ctx.to_owned());
        } else {
            self.starred.remove(ctx);
        }
        self.note = None;
        Toggle { ctx: ctx.to_owned(), on, ticket: self.ticket() }
    }

    /// meter answered `t`: when it didn't take it (and it's still the latest toggle of that
    /// conversation, for this account), the star goes back and a note says so. Whether it went back.
    pub fn toggled(&mut self, t: &Toggle, epoch_now: u64, saved: bool) -> bool {
        let latest = self.last.get(&t.ctx) == Some(&t.ticket.seq);
        if saved || !latest || !self.current(t.ticket, epoch_now) {
            return false;
        }
        if t.on {
            self.starred.remove(&t.ctx);
        } else {
            self.starred.insert(t.ctx.clone());
        }
        self.note = Some((NOT_SAVED.to_owned(), std::time::Instant::now()));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::naming::tests::mock;
    use serde_json::json;

    fn kagent(resume: Option<&str>) -> SessionConfig {
        SessionConfig { backend: BackendKind::Kagent, resume: resume.map(str::to_owned), ..Default::default() }
    }

    fn set(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    fn ids(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn read_only_views_and_local_sessions_cannot_be_starred() {
        assert_eq!(star_context([&kagent(Some("ABC-1"))]), Some("abc-1".into()));
        // The first member with a context is the lead.
        assert_eq!(star_context([&kagent(None), &kagent(Some("c2")), &kagent(Some("c3"))]), Some("c2".into()));
        assert_eq!(star_context([&kagent(None)]), None, "no context yet");
        assert_eq!(star_context([&kagent(Some("  "))]), None);
        let view = SessionConfig { read_only: true, ..kagent(Some("c1")) };
        assert_eq!(star_context([&view]), None, "a read-only view");
        assert_eq!(star_context([&kagent(Some("c1")), &view]), None);
        let local = SessionConfig { backend: BackendKind::ClaudeCli, resume: Some("s1".into()), ..Default::default() };
        assert_eq!(star_context([&local]), None, "not a kagent conversation");
    }

    #[test]
    fn starred_conversations_come_first_in_their_own_order() {
        let starred = [false, true, false, true, false];
        assert_eq!(starred_first(&[0, 1, 2, 3, 4], |i| starred[i]), vec![1, 3, 0, 2, 4]);
        assert_eq!(starred_first(&[0, 1, 2], |_| false), vec![0, 1, 2]);
        assert_eq!(starred_first(&[], |_| true), Vec::<usize>::new());
    }

    #[test]
    fn toggling_shows_at_once_and_goes_back_if_not_saved() {
        let mut s = Stars::new(0);
        let on = s.toggle("c1");
        assert!(on.on && s.is_starred("c1"), "optimistic");
        assert!(!s.toggled(&on, 0, true));
        assert!(s.is_starred("c1") && s.note.is_none());
        let off = s.toggle("c1");
        assert!(!off.on && !s.is_starred("c1"));
        assert!(s.toggled(&off, 0, false), "meter refused: put back");
        assert!(s.is_starred("c1"));
        assert_eq!(s.note.as_ref().map(|n| n.0.as_str()), Some(NOT_SAVED));
        // The next toggle clears the note.
        let again = s.toggle("c1");
        assert!(s.note.is_none());
        assert!(s.toggled(&again, 0, false));
        assert!(s.is_starred("c1"));
    }

    #[test]
    fn a_failed_toggle_superseded_by_a_later_one_is_left_alone() {
        let mut s = Stars::new(0);
        let first = s.toggle("c1"); // on
        let second = s.toggle("c1"); // off
        assert!(!s.toggled(&first, 0, false), "the person has moved on");
        assert!(!s.is_starred("c1"));
        assert!(!s.toggled(&second, 0, true));
        assert!(!s.is_starred("c1"));
    }

    #[test]
    fn answers_across_an_account_change_are_dropped() {
        let mut s = Stars::new(0);
        // A load asked for the previous account.
        let t = s.ticket();
        s.reset(1);
        assert!(!s.loaded(t, 1, &set(&["c1"]), &ids(&["c1"])));
        assert!(!s.is_starred("c1"));
        // A toggle's failure from before the change puts nothing back.
        let mut s = Stars::new(1);
        let off = {
            s.loaded(s.ticket(), 1, &set(&["c1"]), &ids(&["c1"]));
            s.toggle("c1")
        };
        s.reset(2);
        assert!(!s.toggled(&off, 2, false));
        assert!(!s.is_starred("c1") && s.note.is_none());
        // The account changed (Settings) before the fleet took it in: still dropped.
        let mut s = Stars::new(3);
        let t = s.ticket();
        assert!(!s.loaded(t, 4, &set(&["c1"]), &ids(&["c1"])));
        assert!(!s.is_starred("c1"));
        let on = s.toggle("c2");
        assert!(!s.toggled(&on, 4, false), "not this account's to put back");
    }

    #[test]
    fn a_load_never_undoes_a_later_toggle_and_touches_only_what_it_asked() {
        let mut s = Stars::new(0);
        assert!(s.loaded(s.ticket(), 0, &set(&["c1", "c2"]), &ids(&["c1", "c2", "c3"])));
        assert!(s.is_starred("c1") && s.is_starred("c2") && !s.is_starred("c3"));
        let t = s.ticket();
        let on = s.toggle("c3");
        s.toggled(&on, 0, true);
        // An answer from before the toggle (c3 unstarred then) doesn't take the star away.
        assert!(s.loaded(t, 0, &set(&["c1"]), &ids(&["c1", "c2", "c3"])));
        assert!(s.is_starred("c3"));
        assert!(!s.is_starred("c2"), "unstarred elsewhere");
        // A load of one conversation leaves the others.
        assert!(s.loaded(s.ticket(), 0, &set(&[]), &ids(&["c9"])));
        assert!(s.is_starred("c1") && s.is_starred("c3"));
    }

    #[test]
    fn loads_in_batches_spaced_past_the_burst() {
        let all: Vec<String> = (0..(BATCH * (BURST + 2) + 1)).map(|i| format!("c{i}")).collect();
        let plan = batches(&all);
        assert_eq!(plan.len(), BURST + 3, "one read per {BATCH} ids");
        assert!(plan.iter().all(|(_, ids)| !ids.is_empty() && ids.len() <= BATCH));
        assert_eq!(plan.iter().flat_map(|(_, ids)| ids.clone()).collect::<Vec<_>>(), all);
        let waits: Vec<Duration> = plan.iter().map(|(d, _)| *d).collect();
        assert_eq!(&waits[..BURST], &[Duration::ZERO; BURST]);
        assert_eq!(&waits[BURST..], &[SPACING; 3], "the reads past the burst are spaced");
        assert!(batches(&[]).is_empty());
    }

    #[test]
    fn a_batch_read_asks_meter_for_its_ids() {
        let (url, log) = mock(|method, path, _| match (method, path) {
            ("GET", p) if p.starts_with("/conversation-meta?ids=") => {
                let ids = p.trim_start_matches("/conversation-meta?ids=").split(',');
                let body: serde_json::Map<String, serde_json::Value> = ids
                    .map(|id| (id.to_owned(), json!({"manual_name": false, "named_turns": 0, "starred": id.ends_with('7')})))
                    .collect();
                (200, serde_json::Value::Object(body).to_string())
            }
            _ => (404, r#"{"error":"not found"}"#.into()),
        });
        assert_eq!(read_batch(&url, None, &ids(&["c7", "c8", "c17"])).unwrap(), set(&["c7", "c17"]));
        assert_eq!(log.lock().unwrap()[0].1, "/conversation-meta?ids=c7,c8,c17");
        let (url, _) = mock(|_, _, _| (429, "slow down".into()));
        assert!(read_batch(&url, None, &ids(&["c1"])).is_err());
    }

    #[test]
    fn batches_that_came_back_are_kept_when_a_later_one_fails() {
        // Each batch is taken as it arrives; a later 429 takes nothing back.
        let mut s = Stars::new(0);
        let t = s.ticket();
        assert!(s.loaded(t, 0, &set(&["c1"]), &ids(&["c1", "c2"])));
        // (the second batch, c3 and c4, failed: nothing to take)
        assert!(s.is_starred("c1") && !s.is_starred("c2"));
    }

    #[test]
    fn a_star_is_saved_on_its_own() {
        let (url, log) = mock(|_, _, _| (204, String::new()));
        kagent::put_starred(&url, None, "c1", true).unwrap();
        kagent::put_starred(&url, None, "c1", false).unwrap();
        let log = log.lock().unwrap();
        assert_eq!(log[0], ("PUT".into(), "/conversation-meta/c1".into(), json!({"starred": true})));
        assert_eq!(log[1].2, json!({"starred": false}));
        let (url, _) = mock(|_, _, _| (404, r#"{"error":"not found"}"#.into()));
        assert!(kagent::put_starred(&url, None, "c1", true).is_err());
    }
}
