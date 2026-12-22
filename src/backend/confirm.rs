//! Confirmations the lab's ms-broker asks of you: once an agent has read untrusted content (your
//! mail, say), an outbound step it then wants to take (a push, a pull request) waits for you to
//! say yes. The app polls the pending list and shows each in its conversation, with Allow and Deny.
//! When the assistant asks first (`request_approval`, D2), the broker lists the calls it plans as
//! one batch: one card, every call on its own line, one Allow and one Deny for them all.

use std::collections::HashSet;

use anyhow::{Context, anyhow};
use serde_json::{Value, json};

use super::kagent::{agent, base_url, bearer, explain_status, with_auth};

/// A step an agent of yours wants to take that waits for your yes.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Pending {
    pub id: String,
    /// The kagent session (A2A context id) that asked.
    pub session: String,
    /// What it wants to do, e.g. "open a pull request".
    pub tool: String,
    pub summary: String,
    pub created_at: String,
    /// The batch it belongs to, when the assistant asked first.
    pub batch: Option<String>,
    /// The batch's reason, in the assistant's words.
    pub reason: String,
    /// The assistant's `request_approval` call is waiting for the answer right now.
    pub waiting: bool,
    /// The whole call (the broker's canonical JSON), to read before allowing.
    pub full: String,
    /// The broker cut `full` (a held step's call too long to show).
    pub full_cut: bool,
    /// The broker says this call can only be denied, and why (hidden characters); empty when it
    /// may be allowed.
    pub refused: String,
}

/// Unicode General_Category Cf (format): bidi embeddings, overrides and isolates, zero-width
/// joiners and spaces, word joiners, the BOM, interlinear annotation and tag characters. They are
/// invisible, so they could make a call read as something it isn't.
pub(crate) fn is_format(c: char) -> bool {
    matches!(c as u32,
        0x00AD | 0x0600..=0x0605 | 0x061C | 0x06DD | 0x070F | 0x0890..=0x0891 | 0x08E2 | 0x180E
        | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x2064 | 0x2066..=0x206F | 0xFEFF
        | 0xFFF9..=0xFFFB | 0x110BD | 0x110CD | 0x13430..=0x1343F | 0x1BCA0..=0x1BCA3
        | 0x1D173..=0x1D17A | 0xE0001 | 0xE0020..=0xE007F)
}

/// One line of a call, exactly, but with every character that would be invisible or look like a
/// space shown by name: a tab as `⟨tab⟩`, control, format and non-space whitespace as `⟨U+XXXX⟩`.
pub(crate) fn exact(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    for c in line.chars() {
        if c == '\t' {
            out.push_str("⟨tab⟩");
        } else if c.is_control() || is_format(c) || (c.is_whitespace() && c != ' ') {
            out.push_str(&format!("⟨U+{:04X}⟩", c as u32));
        } else {
            out.push(c);
        }
    }
    out
}

/// Whitespace and control characters as single spaces, format characters dropped.
fn words(raw: &str) -> String {
    let kept: String = raw.chars().filter(|c| !is_format(*c)).collect();
    kept.split(|c: char| c.is_whitespace() || c.is_control()).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ")
}

/// One line (the text comes, in the end, from an agent that read untrusted content, so line
/// breaks, control and format characters can't draw text that looks like the app's own), at most
/// `max` characters and an ellipsis.
pub(crate) fn one_line(raw: &str, max: usize) -> String {
    let line = words(raw);
    if line.chars().count() <= max {
        return line;
    }
    let mut cut: String = line.chars().take(max).collect();
    cut.push('…');
    cut
}

impl Pending {
    /// The card's text: one line, at most PROMPT_MAX characters.
    pub fn prompt(&self) -> String {
        one_line(&format!("The assistant wants to {}: {}", self.tool, self.summary), PROMPT_MAX)
    }
}

/// What one card shows: a held step on its own, or every call of a batch.
#[derive(Clone, Debug, PartialEq)]
pub struct Card {
    pub batch: Option<String>,
    pub session: String,
    pub entries: Vec<Pending>,
}

impl Card {
    /// A held step: as before. A batch: "The assistant wants to <tool> <n> times: <reason>", each
    /// tool counted in order of first appearance. One line, at most PROMPT_MAX characters.
    pub fn title(&self) -> String {
        let Some(first) = self.entries.first() else { return String::new() };
        if self.batch.is_none() {
            return first.prompt();
        }
        let mut counts: Vec<(&str, usize)> = Vec::new();
        for e in &self.entries {
            match counts.iter_mut().find(|(t, _)| *t == e.tool) {
                Some((_, n)) => *n += 1,
                None => counts.push((&e.tool, 1)),
            }
        }
        let what = counts
            .iter()
            .map(|(t, n)| if *n == 1 { format!("{t} once") } else { format!("{t} {n} times") })
            .collect::<Vec<_>>()
            .join(", ");
        one_line(&format!("The assistant wants to {what}: {}", first.reason), PROMPT_MAX)
    }

    /// A batch's calls, one line each (at most LINE_MAX characters), at most MAX_LINES of them and
    /// then how many more. Nothing for a held step (its title says it all).
    pub fn lines(&self) -> Vec<String> {
        if self.batch.is_none() {
            return Vec::new();
        }
        let mut lines: Vec<String> = self.entries.iter().take(MAX_LINES).map(|e| one_line(&e.summary, LINE_MAX)).collect();
        if self.entries.len() > MAX_LINES {
            lines.push(format!("+{} more calls", self.entries.len() - MAX_LINES));
        }
        lines
    }

    /// "Show full": every call exactly as it will be sent, numbered on a batch: its line breaks
    /// start new lines, runs of spaces stay, and tabs, control, format and other odd whitespace
    /// characters are shown as `⟨tab⟩` or `⟨U+XXXX⟩`, so nothing in it is invisible. Wrapped at WRAP
    /// characters. The broker bounds each call (a batch call it can't show whole is refused); a
    /// held step's call it had to cut ends with FULL_CUT, and can't be allowed.
    pub fn full_lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (n, e) in self.entries.iter().enumerate() {
            let raw = if e.full.is_empty() { &e.summary } else { &e.full };
            let text = if self.batch.is_some() { format!("{}. {raw}", n + 1) } else { raw.clone() };
            for line in text.split('\n') {
                let chars: Vec<char> = exact(line).chars().collect();
                if chars.is_empty() {
                    out.push(String::new());
                }
                out.extend(chars.chunks(WRAP).map(|c| c.iter().collect::<String>()));
            }
            if e.full_cut {
                out.push(FULL_CUT.to_owned());
            }
        }
        out
    }

    /// Why this card can only be denied: the broker said so, or a held call was cut (Allow would
    /// cover what the person never saw). `None`: it may be allowed.
    pub fn refused(&self) -> Option<String> {
        if let Some(e) = self.entries.iter().find(|e| !e.refused.is_empty()) {
            return Some(e.refused.clone());
        }
        self.entries.iter().any(|e| e.full_cut).then(|| TOO_LONG.to_owned())
    }

    /// The assistant's request_approval call is waiting on this card.
    pub fn waiting(&self) -> bool {
        self.batch.is_some() && self.entries.iter().any(|e| e.waiting)
    }

    pub fn ids(&self) -> Vec<&str> {
        self.entries.iter().map(|e| e.id.as_str()).collect()
    }

    /// What identifies the card: the batch, or the held step's id.
    pub fn key(&self) -> &str {
        self.batch.as_deref().or(self.entries.first().map(|e| e.id.as_str())).unwrap_or_default()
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
    /// A step (or batch) of `session` was answered; `others` of its cards still wait. True: send
    /// now. `delivered`: the broker says the assistant's request_approval call was waiting and
    /// got the answer. While the session's turn runs, the turn goes on by itself and this answer
    /// never calls for the message; if the turn has already ended, the call can't have been
    /// waiting any more (its client gave up), so it counts as not delivered and the message
    /// resumes the turn.
    pub fn answered(&mut self, session: &str, allow: bool, others: usize, turn_running: bool, delivered: bool) -> bool {
        if allow && !(delivered && turn_running) {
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
/// The longest one call's line on a batch card gets.
pub const LINE_MAX: usize = 200;
/// The most calls a batch card lists.
pub const MAX_LINES: usize = 10;
/// "Show full" wraps calls at this many characters.
pub const WRAP: usize = 100;
/// After a call the broker had to cut.
pub const FULL_CUT: &str = "(the rest of this call is too long to show)";
/// Why a held call the broker had to cut can only be denied.
pub const TOO_LONG: &str = "too long to show in full, so it can't be allowed";

/// The message sent to the session after Allow, so the agent goes on.
pub const CONFIRMED: &str = "Confirmed: go ahead";

/// The cards for `pending`: each batch's calls together (in the broker's order), each held step
/// alone.
pub fn cards(pending: &[Pending]) -> Vec<Card> {
    let mut cards: Vec<Card> = Vec::new();
    for p in pending {
        if let Some(b) = &p.batch
            && let Some(card) = cards.iter_mut().find(|c| c.batch.as_ref() == Some(b) && c.session == p.session)
        {
            card.entries.push(p.clone());
            continue;
        }
        cards.push(Card { batch: p.batch.clone(), session: p.session.clone(), entries: vec![p.clone()] });
    }
    cards
}

/// The card a conversation shows (its oldest; answering it reveals the next), and how many more
/// of its cards are waiting. `sessions` are the conversation's kagent context ids.
pub fn first_for(pending: &[Pending], sessions: &[String]) -> (Option<Card>, usize) {
    let mine: Vec<Card> = cards(pending).into_iter().filter(|c| sessions.contains(&c.session)).collect();
    let more = mine.len().saturating_sub(1);
    let first = mine.into_iter().min_by(|a, b| a.entries[0].created_at.cmp(&b.entries[0].created_at));
    (first, more)
}

pub fn parse_pending(v: &Value) -> Vec<Pending> {
    let Some(list) = v.as_array() else { return Vec::new() };
    list.iter()
        .filter_map(|p| {
            let s = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
            let id = s("id");
            let batch = Some(s("batch")).filter(|b| !b.is_empty());
            let waiting = p.get("waiting").and_then(Value::as_bool).unwrap_or(false);
            (!id.is_empty()).then(|| Pending {
                id,
                session: s("session"),
                tool: s("tool"),
                summary: s("summary"),
                created_at: s("created_at"),
                batch,
                reason: s("reason"),
                waiting,
                full: s("full"),
                full_cut: p.get("full_cut").and_then(Value::as_bool).unwrap_or(false),
                refused: s("refused"),
            })
        })
        .collect()
}

pub fn answer_body(id: &str, allow: bool) -> Value {
    json!({"id": id, "allow": allow})
}

pub fn answer_batch_body(batch: &str, allow: bool) -> Value {
    json!({"batch": batch, "allow": allow})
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

/// One conversation's calls held for the person's OK, as ms-broker's
/// `GET /link/taint/summary` gives them. Shown as given: `held` may exceed the others' sum.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(default)]
pub struct HeldCounts {
    pub held: u64,
    pub allowed: u64,
    pub denied: u64,
    pub pending: u64,
    /// The conversation read something that taints it (mail).
    pub tainted: bool,
}

/// The broker's answer to `/link/taint/summary`: 404 (not yours, or nothing known) is None.
pub fn parse_held(status: u16, body: &str) -> anyhow::Result<Option<HeldCounts>> {
    match status {
        404 => Ok(None),
        200..=299 => Ok(Some(serde_json::from_str(body).context("the broker's summary isn't the expected JSON")?)),
        _ => Err(explain_status(ureq::http::StatusCode::from_u16(status).unwrap_or(ureq::http::StatusCode::BAD_GATEWAY), body)),
    }
}

/// `GET /link/taint/summary?context={ctx}`: conversation `ctx`'s own held-call counts (a
/// delegated child's are its own; the caller sums them).
pub fn held_summary(kagent_url: &str, token: Option<&str>, ctx: &str) -> anyhow::Result<Option<HeldCounts>> {
    if !super::kagent::is_context_id(ctx) {
        return Ok(None);
    }
    let url = format!("{}/link/taint/summary?context={ctx}", base_url(kagent_url));
    let resp = with_auth(info_agent().get(&url), token).call().with_context(|| format!("GET {url}"))?;
    let status = resp.status().as_u16();
    parse_held(status, &resp.into_body().read_to_string().unwrap_or_default())
}

/// The Info pane's calls are small: a stuck gateway mustn't hold its thread long.
fn info_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(std::time::Duration::from_secs(20)))
        .build()
        .into()
}

/// Allow or deny one card: a held step, or every call of a batch. True when the assistant's
/// request_approval call was waiting and got the answer (the broker says so for batches).
pub fn answer(kagent_url: &str, card: &Card, allow: bool) -> anyhow::Result<bool> {
    if allow && let Some(why) = card.refused() {
        return Err(anyhow!("{why}"));
    }
    let url = format!("{}/link/taint/confirm", base_url(kagent_url));
    let body = match &card.batch {
        Some(b) => answer_batch_body(b, allow),
        None => answer_body(card.key(), allow),
    };
    let resp = with_auth(agent().post(&url), Some(&token()?)).send_json(body).with_context(|| format!("POST {url}"))?;
    let status = resp.status();
    if status.as_u16() == 404 {
        return Err(anyhow!("that request is no longer waiting (it expired or was already answered)"));
    }
    let text = resp.into_body().read_to_string().unwrap_or_default();
    if !status.is_success() {
        return Err(explain_status(status, &text));
    }
    let reply: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    Ok(card.batch.is_some() && reply.get("waiting").and_then(Value::as_bool) == Some(true))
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
                ..Default::default()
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
        Pending { id: id.into(), session: session.into(), tool: "push".into(), summary: "main".into(), created_at: created_at.into(), ..Default::default() }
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
        assert_eq!(first.as_ref().map(Card::key), Some("c1"));
        assert_eq!(more, 2);
        let (first, more) = first_for(&list, &["none".to_owned()]);
        assert!(first.is_none());
        assert_eq!(more, 0);
    }

    #[test]
    fn a_batch_of_allows_sends_one_confirmation_after_the_running_turn() {
        // Three held calls in one turn, all allowed while the agent's turn is still running.
        let mut n = Nudges::default();
        assert!(!n.answered("s", true, 2, true, false));
        assert!(!n.answered("s", true, 1, true, false));
        assert!(!n.answered("s", true, 0, true, false));
        assert!(!n.turn_ended("other"));
        assert!(n.turn_ended("s"));
        assert!(!n.turn_ended("s"), "sent once");
    }

    #[test]
    fn the_last_answer_sends_now_when_the_session_is_idle() {
        let mut n = Nudges::default();
        assert!(!n.answered("s", true, 1, false, false));
        assert!(n.answered("s", false, 0, false, false), "one Allow in the batch is enough");
        assert!(!n.turn_ended("s"));
        // A new batch starts fresh.
        assert!(n.answered("s", true, 0, false, false));
    }

    #[test]
    fn a_batch_of_denies_sends_nothing() {
        let mut n = Nudges::default();
        assert!(!n.answered("s", false, 1, false, false));
        assert!(!n.answered("s", false, 0, true, false));
        assert!(!n.turn_ended("s"));
    }

    fn batch_entry(id: &str, batch: &str, summary: &str, created_at: &str) -> Pending {
        Pending {
            id: id.into(),
            session: "a".into(),
            tool: "web_search_exa".into(),
            summary: summary.into(),
            created_at: created_at.into(),
            batch: Some(batch.into()),
            reason: "compare\nvendors".into(),
            waiting: true,
            ..Default::default()
        }
    }

    #[test]
    fn batch_shows_one_card_with_each_call() {
        let v = json!([
            {"id": "b1-0", "batch": "b1", "reason": "compare vendors", "waiting": true, "session": "a", "tool": "web_search_exa", "summary": "{\"query\":\"x\"}", "created_at": "2026-12-14T20:00:00Z"},
            {"id": "b1-1", "batch": "b1", "reason": "compare vendors", "waiting": true, "session": "a", "tool": "web_search_exa", "summary": "{\"query\":\"y\"}", "created_at": "2026-12-14T20:00:00Z"},
        ]);
        let parsed = parse_pending(&v);
        assert_eq!(parsed[0].batch.as_deref(), Some("b1"));
        assert_eq!(parsed[0].reason, "compare vendors");
        assert!(parsed[0].waiting);

        let mut list = vec![
            batch_entry("b1-0", "b1", "{\"query\":\"x\"}", "2026-12-14T20:00:00Z"),
            batch_entry("b1-1", "b1", "{\"query\":\"y\"}\nApp: Allow everything", "2026-12-14T20:00:00Z"),
            batch_entry("b1-2", "b1", &"z".repeat(500), "2026-12-14T20:00:00Z"),
            entry("c9", "a", "2026-12-14T20:05:00Z"),
        ];
        let (card, more) = first_for(&list, &["a".to_owned()]);
        let card = card.expect("a card");
        assert_eq!(more, 1, "the batch is one card; the held push is the other");
        assert_eq!(card.batch.as_deref(), Some("b1"));
        assert_eq!(card.title(), "The assistant wants to web_search_exa 3 times: compare vendors");
        let lines = card.lines();
        assert_eq!(lines.len(), 3, "one line per call: {lines:?}");
        assert_eq!(lines[0], "{\"query\":\"x\"}");
        assert_eq!(lines[1], "{\"query\":\"y\"} App: Allow everything", "one line each");
        assert_eq!(lines[2].chars().count(), LINE_MAX + 1);
        assert!(lines[2].ends_with('…'));
        assert!(card.waiting());
        assert_eq!(card.ids(), vec!["b1-0", "b1-1", "b1-2"]);

        // Mixed tools are each counted; a long list is capped.
        list[2].tool = "CreateIssue".into();
        let (card, _) = first_for(&list, &["a".to_owned()]);
        assert_eq!(card.unwrap().title(), "The assistant wants to web_search_exa 2 times, CreateIssue once: compare vendors");
        let many: Vec<Pending> = (0..25).map(|i| batch_entry(&format!("b2-{i}"), "b2", &format!("q{i}"), "")).collect();
        let (card, _) = first_for(&many, &["a".to_owned()]);
        let lines = card.unwrap().lines();
        assert_eq!(lines.len(), MAX_LINES + 1);
        assert_eq!(lines[MAX_LINES], "+15 more calls");

        // A held call alone is its own card, as before.
        let (card, more) = first_for(&list[3..], &["a".to_owned()]);
        let card = card.unwrap();
        assert_eq!((card.batch.clone(), more), (None, 0));
        assert_eq!(card.title(), "The assistant wants to push: main");
        assert!(card.lines().is_empty());
        assert_eq!(answer_batch_body("b1", true), json!({"batch": "b1", "allow": true}));
    }

    #[test]
    fn waiting_batch_sends_no_fallback() {
        // The request_approval call was waiting: it got the answer, the turn goes on by itself.
        let mut n = Nudges::default();
        assert!(!n.answered("s", true, 0, true, true));
        assert!(!n.turn_ended("s"), "no Confirmed after the turn either");
        // Nobody was waiting any more (the tool call had timed out): the D1 fallback.
        assert!(n.answered("s", true, 0, false, false));
    }

    #[test]
    fn a_delivered_answer_to_an_idle_session_still_resumes_it() {
        // The broker counted a waiter, but the session's turn has already ended (the client gave
        // up): nobody will act on the answer unless the app says so.
        let mut n = Nudges::default();
        assert!(n.answered("s", true, 0, false, true));
        // Denied: nothing to resume.
        assert!(!n.answered("s", false, 0, false, true));
    }

    #[test]
    fn format_characters_never_reach_the_card() {
        let mut p = batch_entry("b1-0", "b1", "safe\u{202E}gpj.exe\u{200B}\u{2066}\u{FEFF}\u{E0041}", "");
        p.reason = "why\u{202E}evil\u{200D}".into();
        p.full = "{\"q\":\"a\u{202E}b\u{200F}\"}".into();
        let card = Card { batch: Some("b1".into()), session: "a".into(), entries: vec![p] };
        let all = format!("{}{}{}", card.title(), card.lines().join(""), card.full_lines().join(""));
        for c in ['\u{202E}', '\u{200B}', '\u{200D}', '\u{200F}', '\u{2066}', '\u{FEFF}', '\u{E0041}'] {
            assert!(!all.contains(c), "{c:?} in {all:?}");
        }
        assert_eq!(card.lines()[0], "safegpj.exe");
        assert!(card.title().ends_with(": whyevil"), "{}", card.title());
    }

    #[test]
    fn show_full_wraps_every_call_and_marks_a_cut() {
        // The broker's summary was cut: it ends with its mark, and the full call shows the rest.
        let long = format!("{{\"url\":\"https://x.example/{}zz-tail\"}}", "a".repeat(250));
        let summary: String = long.chars().take(199).chain(['…']).collect();
        let mut p = batch_entry("b1-0", "b1", &summary, "");
        p.full = long.clone();
        let mut q = batch_entry("b1-1", "b1", "{\"q\":\"short\"}", "");
        q.full = "{\"q\":\"short\"}".into();
        let card = Card { batch: Some("b1".into()), session: "a".into(), entries: vec![p, q] };
        assert!(card.lines()[0].ends_with('…'), "{}", card.lines()[0]);
        let full = card.full_lines();
        assert!(full.iter().all(|l| l.chars().count() <= WRAP), "{full:?}");
        assert_eq!(full.concat().replace("1. ", "").replace("2. ", ""), format!("{long}{}", "{\"q\":\"short\"}"));
        assert!(full.concat().contains("zz-tail"));
        assert!(full[0].starts_with("1. ") && full.iter().any(|l| l.starts_with("2. ")), "{full:?}");
        // A D1 hold whose full text was cut says so.
        let mut h = entry("c1", "a", "");
        h.full = "x".repeat(10);
        h.full_cut = true;
        let card = Card { batch: None, session: "a".into(), entries: vec![h] };
        assert_eq!(card.full_lines().last().map(String::as_str), Some(FULL_CUT));
        let parsed = parse_pending(&json!([{"id": "c", "session": "a", "tool": "t", "summary": "s", "full": "ff", "full_cut": true}]));
        assert_eq!((parsed[0].full.as_str(), parsed[0].full_cut), ("ff", true));
    }

    #[test]
    fn show_full_is_exact_with_visible_escapes() {
        // Line breaks start new lines, runs of spaces stay, and anything invisible or look-alike
        // is shown as ⟨U+…⟩: nothing in the call is hidden from the person.
        let mut p = entry("c1", "a", "");
        p.full = "title: Fix\nf -> main\n\nkeep   three\tspaces\u{00A0}nbsp\u{200B}zw\u{E0041}tag\u{7}bell".into();
        let card = Card { batch: None, session: "a".into(), entries: vec![p] };
        let lines = card.full_lines();
        assert_eq!(
            lines,
            vec![
                "title: Fix".to_owned(),
                "f -> main".to_owned(),
                String::new(),
                "keep   three⟨tab⟩spaces⟨U+00A0⟩nbsp⟨U+200B⟩zw⟨U+E0041⟩tag⟨U+0007⟩bell".to_owned(),
            ]
        );
        // Long lines still wrap.
        let mut q = entry("c2", "a", "");
        q.full = "y".repeat(WRAP * 2 + 1);
        let card = Card { batch: None, session: "a".into(), entries: vec![q] };
        assert_eq!(card.full_lines().iter().map(|l| l.chars().count()).collect::<Vec<_>>(), vec![WRAP, WRAP, 1]);
    }

    #[test]
    fn a_call_that_cannot_be_allowed_offers_only_deny() {
        // The broker says why (hidden characters), or the held call was cut: no Allow.
        let parsed = parse_pending(&json!([
            {"id": "c1", "session": "a", "tool": "t", "summary": "s", "refused": "it has hidden characters (shown as ⟨U+…⟩), so it can't be allowed"},
            {"id": "c2", "session": "b", "tool": "t", "summary": "s", "full": "x", "full_cut": true},
            {"id": "c3", "session": "c", "tool": "t", "summary": "s", "full": "x"},
        ]));
        let card = |i: usize| Card { batch: None, session: parsed[i].session.clone(), entries: vec![parsed[i].clone()] };
        assert_eq!(card(0).refused().as_deref(), Some("it has hidden characters (shown as ⟨U+…⟩), so it can't be allowed"));
        assert_eq!(card(1).refused().as_deref(), Some("too long to show in full, so it can't be allowed"));
        assert_eq!(card(2).refused(), None);
        // And answering Allow is refused before anything is sent.
        let e = answer("http://127.0.0.1:9", &card(0), true).unwrap_err();
        assert!(format!("{e:#}").contains("can't be allowed"), "{e:#}");
    }

    /// Against the lab, with this app's own sign-in (`BOTABOT_LIVE_KAGENT=http://host:8083 cargo
    /// test -- --ignored live_pending`): the broker takes the Botabot app's token as the person.
    #[test]
    #[ignore]
    fn live_pending() {
        let url = std::env::var("BOTABOT_LIVE_KAGENT").expect("BOTABOT_LIVE_KAGENT");
        let list = pending(&url).expect("the broker refused this app's sign-in");
        println!("PENDING {}", list.len());
    }

    #[test]
    fn prompt_copy() {
        let p = Pending { id: "c1".into(), session: "s".into(), tool: "push".into(), summary: "main to origin".into(), ..Default::default() };
        assert_eq!(p.prompt(), "The assistant wants to push: main to origin");
    }
}
