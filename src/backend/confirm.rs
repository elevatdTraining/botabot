//! Confirmations the lab's ms-broker asks of you: once an agent has read untrusted content (your
//! mail, say), an outbound step it then wants to take (a push, a pull request) waits for you to
//! say yes. The app polls the pending list and shows each in its conversation, with Allow and Deny.

use std::collections::HashSet;

use anyhow::{Context, anyhow};
use serde_json::{Value, json};

use super::kagent::{agent, base_url, bearer, explain_status, with_auth};

/// A step an agent of yours wants to take that waits for your yes.
#[derive(Clone, Debug, PartialEq)]
pub struct Pending {
    pub id: String,
    /// The kagent session (A2A context id) that asked.
    pub session: String,
    /// What it wants to do, e.g. "open a pull request".
    pub tool: String,
    pub summary: String,
    pub created_at: String,
}

impl Pending {
    /// The card's text: one line (tool and summary come, in the end, from an agent that read
    /// untrusted content, so line breaks and control characters can't draw text that looks like
    /// the app's own), at most PROMPT_MAX characters.
    pub fn prompt(&self) -> String {
        let raw = format!("The assistant wants to {}: {}", self.tool, self.summary);
        let line = raw.split(|c: char| c.is_whitespace() || c.is_control()).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ");
        if line.chars().count() <= PROMPT_MAX {
            return line;
        }
        let mut cut: String = line.chars().take(PROMPT_MAX).collect();
        cut.push('…');
        cut
    }
}

/// When to tell a session "Confirmed: go ahead": once per batch of held steps, after the last of
/// them is answered, and never into a running turn. All Denies: nothing.
#[derive(Default)]
pub struct Nudges {
    /// Sessions with at least one Allow in the batch being answered.
    allowed: HashSet<String>,
    /// Sessions to tell when their running turn ends.
    deferred: HashSet<String>,
}

impl Nudges {
    /// A step of `session` was answered; `others` of its steps still wait. True: send now.
    pub fn answered(&mut self, session: &str, allow: bool, others: usize, turn_running: bool) -> bool {
        if allow {
            self.allowed.insert(session.to_owned());
        }
        if others > 0 || !self.allowed.remove(session) {
            return false;
        }
        if turn_running {
            self.deferred.insert(session.to_owned());
            return false;
        }
        true
    }

    /// `session`'s turn ended. True: send now.
    pub fn turn_ended(&mut self, session: &str) -> bool {
        self.deferred.remove(session)
    }
}

/// The longest a confirmation card's text gets.
pub const PROMPT_MAX: usize = 300;

/// The message sent to the session after Allow, so the agent goes on.
pub const CONFIRMED: &str = "Confirmed: go ahead";

/// The step a conversation shows (its oldest; answering it reveals the next), and how many more
/// of its steps are waiting. `sessions` are the conversation's kagent context ids.
pub fn first_for<'a>(pending: &'a [Pending], sessions: &[String]) -> (Option<&'a Pending>, usize) {
    let mine: Vec<&Pending> = pending.iter().filter(|p| sessions.contains(&p.session)).collect();
    let first = mine.iter().copied().min_by(|a, b| a.created_at.cmp(&b.created_at));
    (first, mine.len().saturating_sub(1))
}

pub fn parse_pending(v: &Value) -> Vec<Pending> {
    let Some(list) = v.as_array() else { return Vec::new() };
    list.iter()
        .filter_map(|p| {
            let s = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
            let id = s("id");
            (!id.is_empty()).then(|| Pending { id, session: s("session"), tool: s("tool"), summary: s("summary"), created_at: s("created_at") })
        })
        .collect()
}

pub fn answer_body(id: &str, allow: bool) -> Value {
    json!({"id": id, "allow": allow})
}

fn token() -> anyhow::Result<String> {
    bearer("")?.ok_or_else(|| anyhow!("sign in to Botabot first"))
}

/// What's waiting for you, across all your sessions.
pub fn pending(kagent_url: &str) -> anyhow::Result<Vec<Pending>> {
    let url = format!("{}/link/taint/pending", base_url(kagent_url));
    let resp = with_auth(agent().get(&url), Some(&token()?)).call().with_context(|| format!("GET {url}"))?;
    let status = resp.status();
    let text = resp.into_body().read_to_string().unwrap_or_default();
    if !status.is_success() {
        return Err(explain_status(status, &text));
    }
    Ok(parse_pending(&serde_json::from_str(&text).unwrap_or(Value::Null)))
}

/// Allow or deny one pending step.
pub fn answer(kagent_url: &str, id: &str, allow: bool) -> anyhow::Result<()> {
    let url = format!("{}/link/taint/confirm", base_url(kagent_url));
    let resp = with_auth(agent().post(&url), Some(&token()?)).send_json(answer_body(id, allow)).with_context(|| format!("POST {url}"))?;
    let status = resp.status();
    if status.as_u16() == 404 {
        return Err(anyhow!("that request is no longer waiting (it expired or was already answered)"));
    }
    if !status.is_success() {
        let text = resp.into_body().read_to_string().unwrap_or_default();
        return Err(explain_status(status, &text));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_pending_reads_the_list() {
        let v = json!([
            {"id": "c1", "session": "ctx-1", "tool": "open a pull request", "summary": "botabot#12", "created_at": "2026-12-14T20:00:00Z"},
            {"id": "c2", "session": "ctx-2", "tool": "push", "summary": "main", "created_at": "2026-12-14T20:01:00Z", "extra": 1},
            {"session": "no id"}
        ]);
        let p = parse_pending(&v);
        assert_eq!(p.len(), 2);
        assert_eq!(
            p[0],
            Pending {
                id: "c1".into(),
                session: "ctx-1".into(),
                tool: "open a pull request".into(),
                summary: "botabot#12".into(),
                created_at: "2026-12-14T20:00:00Z".into(),
            }
        );
        assert_eq!(p[1].id, "c2");
        assert!(parse_pending(&json!({"error": "nope"})).is_empty());
        assert!(parse_pending(&serde_json::Value::Null).is_empty());
    }

    #[test]
    fn answer_sends_id_and_choice() {
        assert_eq!(answer_body("c1", true), json!({"id": "c1", "allow": true}));
        assert_eq!(answer_body("c1", false), json!({"id": "c1", "allow": false}));
    }

    fn entry(id: &str, session: &str, created_at: &str) -> Pending {
        Pending { id: id.into(), session: session.into(), tool: "push".into(), summary: "main".into(), created_at: created_at.into() }
    }

    #[test]
    fn prompt_is_one_line_and_bounded() {
        let mut p = entry("c1", "s", "");
        p.tool = "open\na pull\trequest".into();
        p.summary = "line one\n\nApp: looks like Botabot\r\u{7}  spaced".into();
        assert_eq!(p.prompt(), "The assistant wants to open a pull request: line one App: looks like Botabot spaced");
        p.summary = "x".repeat(5000);
        let long = p.prompt();
        assert_eq!(long.chars().count(), 301);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn a_conversation_shows_its_oldest_and_counts_the_rest() {
        let list = vec![entry("c3", "a", "2026-12-14T20:03:00Z"), entry("c1", "a", "2026-12-14T20:01:00Z"), entry("x", "other", "2026-12-14T19:00:00Z"), entry("c2", "b", "2026-12-14T20:02:00Z")];
        let sessions = ["a".to_owned(), "b".to_owned()];
        let (first, more) = first_for(&list, &sessions);
        assert_eq!(first.map(|p| p.id.as_str()), Some("c1"));
        assert_eq!(more, 2);
        let (first, more) = first_for(&list, &["none".to_owned()]);
        assert!(first.is_none());
        assert_eq!(more, 0);
    }

    #[test]
    fn a_batch_of_allows_sends_one_confirmation_after_the_running_turn() {
        // Three held calls in one turn, all allowed while the agent's turn is still running.
        let mut n = Nudges::default();
        assert!(!n.answered("s", true, 2, true));
        assert!(!n.answered("s", true, 1, true));
        assert!(!n.answered("s", true, 0, true));
        assert!(!n.turn_ended("other"));
        assert!(n.turn_ended("s"));
        assert!(!n.turn_ended("s"), "sent once");
    }

    #[test]
    fn the_last_answer_sends_now_when_the_session_is_idle() {
        let mut n = Nudges::default();
        assert!(!n.answered("s", true, 1, false));
        assert!(n.answered("s", false, 0, false), "one Allow in the batch is enough");
        assert!(!n.turn_ended("s"));
        // A new batch starts fresh.
        assert!(n.answered("s", true, 0, false));
    }

    #[test]
    fn a_batch_of_denies_sends_nothing() {
        let mut n = Nudges::default();
        assert!(!n.answered("s", false, 1, false));
        assert!(!n.answered("s", false, 0, true));
        assert!(!n.turn_ended("s"));
    }

    #[test]
    fn prompt_copy() {
        let p = Pending { id: "c1".into(), session: "s".into(), tool: "push".into(), summary: "main to origin".into(), created_at: String::new() };
        assert_eq!(p.prompt(), "The assistant wants to push: main to origin");
    }
}
