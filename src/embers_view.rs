//! The pinned conversation: each person's one assistant conversation, at the top of the list,
//! named after their ember ("Navi") or "Assistant". Besides its own messages it shows, by time:
//!
//! - **Navi's cards** ("Navi, on its own"): what the ember prepared overnight, each a request with
//!   the tentative hold it placed and the reply, with Approve (as shown, or as edited), Edit and
//!   Decline. A card the broker stopped sending mid-way may have gone: it says so, with Dismiss.
//! - **Mail answers** ("From your mail"): what the mail agent answered the assistant, kept by the
//!   broker and drawn here, with Use this. They draw the same way in any other kagent
//!   conversation whose transcript names one (`shown_id`): the broker shows, rather than returns,
//!   an answer to any session that hasn't read mail.
//!
//! Both are drawn by the app and never given to the assistant's model (D1): a card's words were
//! written by a session that read someone else's mail, and a mail answer reaches the session only
//! through Use this, which has the broker record first that the session has read mail. Every word
//! on them came from an agent that read mail or chat: plain text only, nothing invisible.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, SystemTime};

use gpui::{AnyElement, ClickEvent, Context, Entity, EntityId, Focusable, FontWeight, SharedString, Task, Window, div, prelude::*, px};
use gpui_component::input::{Textarea, TextareaState};

use super::{Fleet, Kind, button};
use crate::backend::confirm::{exact, one_line};
use crate::backend::embers::{self, Channel, EmberCard, Reply};
use crate::backend::shown::{self, ShownBlock};
use crate::backend::{BackendKind, SessionConfig};
use crate::session::{Entry, Session};
use crate::{auth, store, theme};

/// How often the pinned conversation asks the broker again while it's showing.
const REFRESH_EVERY: Duration = Duration::from_secs(30);
/// The longest a card's summary line gets.
const SUMMARY_MAX: usize = 300;
/// What Use this puts before the answer, as the person's own words.
pub const FROM_MY_MAIL: &str = "From my mail:";
/// The sending card's line (the broker's own wording, as a sentence).
pub const MAYBE_SENT_LINE: &str = "This may have been sent — check your Sent Items";
/// The demo pinned conversation's (made-up) kagent session.
const DEMO_SESSION: &str = "demo-pinned";

/// `BOTABOT_EMBERS_DEMO=1`: a pinned "Navi" with made-up cards and a mail answer, no network.
pub(super) fn demo() -> bool {
    std::env::var("BOTABOT_EMBERS_DEMO").as_deref() == Ok("1")
}

#[derive(Default)]
pub struct Embers {
    list: Vec<EmberCard>,
    /// The last refresh failed; the list is from before.
    error: Option<String>,
    /// The person's ember's name, as the broker last said (`/link/ember/mine`).
    mine: Option<String>,
    /// When each card was first listed: where it sits in the conversation (the broker's list has
    /// no time of its own).
    first_seen: HashMap<String, SystemTime>,
    /// Cards being edited: the reply as you're writing it, and the `draft_hash` of the draft you
    /// started from (what Approve says you saw, even if a refresh brings a newer one meanwhile).
    editing: HashMap<String, (Entity<TextareaState>, String)>,
    /// Being approved, declined or dismissed right now.
    busy: HashSet<String>,
    /// What happened to a card's last answer, shown on it.
    notes: HashMap<String, String>,
    /// Cards settled here (sent, declined, dismissed): a line where the card was.
    settled: Vec<(SystemTime, String)>,
    /// An approve had no approval token (or the broker refused it): sign in again to send.
    needs_sign_in: bool,
    /// Mail answers shown in the pinned conversation's sessions (earlier ones included), by
    /// session, oldest session first. An earlier session's are asked once.
    shown: Vec<(String, Vec<ShownBlock>)>,
    /// The last ask for a conversation's answers failed (by conversation).
    shown_error: HashMap<EntityId, String>,
    /// Use this, on its way / done.
    using: HashSet<String>,
    used: HashSet<String>,
    shown_notes: HashMap<String, String>,
    _poll: Option<Task<()>>,
    _task: Option<Task<()>>,
    _shown_tasks: HashMap<EntityId, Task<()>>,
}

impl Embers {
    fn set(&mut self, list: Vec<EmberCard>) {
        let now = SystemTime::now();
        for c in &list {
            self.first_seen.entry(c.id.clone()).or_insert(now);
        }
        let listed = |id: &String| list.iter().any(|c| &c.id == id);
        self.editing.retain(|id, _| listed(id));
        // A card that went away with something to say (settled elsewhere): said where it was.
        let gone: Vec<(SystemTime, String)> =
            self.notes.iter().filter(|(id, _)| !listed(id)).map(|(id, n)| (self.first_seen.get(id).copied().unwrap_or(now), n.clone())).collect();
        self.settled.extend(gone);
        self.notes.retain(|id, _| listed(id));
        self.list = list;
    }

    /// Card `id` is settled: off the list, with `what` said where it was.
    fn settle(&mut self, id: &str, what: String) {
        self.notes.remove(id);
        let seen = self.first_seen.get(id).copied();
        let at = self.list.iter().find(|c| c.id == id).and_then(|c| card_time(c, seen)).or(seen).unwrap_or_else(SystemTime::now);
        self.settled.push((at, what));
        let list = self.list.iter().filter(|c| c.id != id).cloned().collect();
        self.set(list);
    }
}

/// "Navi" for "navi".
fn ember_name(raw: &str) -> String {
    let name = one_line(raw, 40);
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => "Your ember".into(),
    }
}

/// The pinned conversation's name from the person's cards: their ember's. None: no card names
/// one (the name stays as it is).
pub fn pinned_name(cards: &[EmberCard]) -> Option<String> {
    cards.iter().map(|c| one_line(&c.ember, 40)).find(|e| !e.trim().is_empty()).map(|e| ember_name(&e))
}

/// The pinned conversation's name: the broker's word on the person's ember (`/link/ember/mine`:
/// their ember's name, or "Assistant" when they have none); when it couldn't be asked, from
/// their cards ([`pinned_name`]). None: leave it as it is.
pub fn pinned_title(mine: Option<Option<&str>>, cards: &[EmberCard]) -> Option<String> {
    match mine {
        Some(Some(name)) => Some(ember_name(name)),
        Some(None) => Some(store::PINNED_NAME.to_owned()),
        None => pinned_name(cards),
    }
}

/// What a failed refresh of the cards says: the ember by name (the broker's word, else the
/// cards'), or "your ember".
fn cards_error(mine: Option<&str>, cards: &[EmberCard]) -> String {
    let name = mine.filter(|n| !n.trim().is_empty()).map(ember_name).or_else(|| pinned_name(cards));
    match name {
        Some(n) => format!("Couldn't refresh {n}'s cards"),
        None => "Couldn't refresh your ember's cards".to_owned(),
    }
}

/// RFC 3339 as a time; None when it can't be read (or is before 1970).
fn rfc3339(t: &str) -> Option<SystemTime> {
    let ts = t.trim().parse::<jiff::Timestamp>().ok()?;
    u64::try_from(ts.as_millisecond()).ok().map(|ms| SystemTime::UNIX_EPOCH + Duration::from_millis(ms))
}

/// Where a card sits: when the ember made it, if the broker says, else when it was first listed.
pub fn card_time(card: &EmberCard, first_seen: Option<SystemTime>) -> Option<SystemTime> {
    card.created.as_deref().and_then(rfc3339).or(first_seen)
}

/// The draft as shown: its own lines, anything invisible or look-alike named (`⟨U+…⟩`).
fn plain_lines(text: &str) -> Vec<String> {
    text.split('\n').map(exact).collect()
}

/// What Approve sends: the edited text (None while it's empty), or the draft as shown. Outer None:
/// nothing to send (a mail draft whose text the broker doesn't have, not yet edited).
fn to_send(card: &EmberCard, edited: Option<&str>) -> Option<Option<String>> {
    match edited {
        Some(t) if t.trim().is_empty() => None,
        Some(t) => Some(Some(t.to_owned())),
        None if card.draft_text.is_some() => Some(None),
        None => None,
    }
}

/// What a card offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardAction {
    Approve,
    Edit,
    Decline,
    Dismiss,
}

/// An open card is approved (as shown or edited) or declined; one the broker stopped sending
/// mid-way may have gone, so it can only be dismissed.
pub fn card_actions(card: &EmberCard) -> &'static [CardAction] {
    if embers::is_sending(card) { &[CardAction::Dismiss] } else { &[CardAction::Approve, CardAction::Edit, CardAction::Decline] }
}

/// Approve's `seen` and `text`. `edit`: the text being written and the `draft_hash` of the draft
/// the edit started from, which is what was seen (a refresh meanwhile may list a newer draft:
/// approving names the old one, so the broker refuses rather than send over a draft not seen).
/// None: nothing to send yet, or not a card that can be approved.
pub fn approve_args(card: &EmberCard, edit: Option<(&str, &str)>) -> Option<(String, Option<String>)> {
    if !card_actions(card).contains(&CardAction::Approve) {
        return None;
    }
    let (edited, seen) = match edit {
        Some((text, seen)) => (Some(text), seen.to_owned()),
        None => (None, card.draft_hash.clone()),
    };
    to_send(card, edited).map(|text| (seen, text))
}

/// Use this goes only into the session the answer was shown in, while it's the pinned
/// conversation's current one (an answer from before Start fresh stays where it was).
pub fn can_use(block_session: &str, current: Option<&str>) -> bool {
    !block_session.is_empty() && current == Some(block_session)
}

/// The person's message Use this sends: the answer, prefixed. None: not this session's.
pub fn use_this(block_session: &str, current: Option<&str>, text: &str) -> Option<String> {
    can_use(block_session, current).then(|| format!("{FROM_MY_MAIL}\n\n{text}"))
}

/// Whether a transcript names a mail answer shown to the person (a tool result with `shown_id`:
/// what the model was told instead of the answer).
pub fn names_shown(transcript: &[Entry]) -> bool {
    transcript.iter().any(|e| matches!(e, Entry::Tool { result: Some((_, text)), .. } if text.contains("shown_id")))
}

/// The sessions of a conversation whose mail answers to draw in it: the pinned one's (earlier
/// ones too, oldest first) always; any other kagent conversation's current one once its
/// transcript names a shown answer. Empty otherwise (nothing is asked).
pub fn shown_sessions(config: &SessionConfig, transcript: &[Entry]) -> Vec<String> {
    if config.backend != BackendKind::Kagent || !(config.pinned || names_shown(transcript)) {
        return Vec::new();
    }
    config.earlier.iter().cloned().chain(config.resume.clone()).filter(|s| !s.is_empty()).collect()
}

/// The sessions whose mail answers to ask for: the current one every time, an earlier one (from
/// before Start fresh: nothing new is shown there) only until its answers have been read once.
pub fn shown_to_ask(sessions: &[String], current: Option<&str>, have: &[(String, Vec<ShownBlock>)]) -> Vec<String> {
    sessions.iter().filter(|s| current == Some(s.as_str()) || !have.iter().any(|(h, _)| h == *s)).cloned().collect()
}

/// Where an inline item goes among the conversation's entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    Entry(usize),
    Inline(usize),
}

/// The conversation's entries in their own order, each inline item before the first entry later
/// than it (so after any at the same time), inline items among themselves by time.
pub fn merge_by_time(entries: &[SystemTime], inline: &[SystemTime]) -> Vec<Slot> {
    let mut order: Vec<usize> = (0..inline.len()).collect();
    order.sort_by_key(|&j| (inline[j], j));
    let mut out = Vec::with_capacity(entries.len() + inline.len());
    let mut k = 0;
    for (i, at) in entries.iter().enumerate() {
        while k < order.len() && inline[order[k]] < *at {
            out.push(Slot::Inline(order[k]));
            k += 1;
        }
        out.push(Slot::Entry(i));
    }
    out.extend(order[k..].iter().map(|&j| Slot::Inline(j)));
    out
}

/// When a mail answer sits in the conversation: at the step whose result names it (`shown_id`,
/// what the model was told), else when the broker recorded it. None: neither is known.
pub fn block_time(block: &ShownBlock, results: &[(SystemTime, String)]) -> Option<SystemTime> {
    if !block.id.is_empty()
        && let Some((at, _)) = results.iter().find(|(_, text)| text.contains(&block.id))
    {
        return Some(*at);
    }
    rfc3339(&block.created)
}

impl Fleet {
    fn embers_url(&self, cx: &gpui::App) -> String {
        self.form.kagent_url.read(cx).value().trim().to_owned()
    }

    /// Whose pinned conversation shows ([`store::PinnedOwner`]).
    pub(super) fn pinned_owner_ref(&self) -> store::PinnedOwner<'_> {
        if !self.auth_configured {
            Some(None)
        } else {
            self.account.as_ref().map(|a| Some(a.object_id.as_str()))
        }
    }

    /// The signed-in account's pinned conversation (in the demo, the demo's).
    pub(super) fn pinned_ix(&self, cx: &gpui::App) -> Option<usize> {
        if demo() {
            return self.sessions.iter().position(|s| s.read(cx).config.pinned && s.read(cx).config.demo);
        }
        store::pinned_for(self.sessions.iter().map(|s| &s.read(cx).config), self.pinned_owner_ref())
    }

    /// The account changed: every other account's pinned conversation is stopped and dropped
    /// from memory (its transcript, history and name stay theirs), the new account's own is loaded
    /// afresh, as them. Nothing of another's stays selected.
    pub(super) fn switch_pinned(&mut self, cx: &mut Context<Self>) {
        for session in self.sessions.clone() {
            let config = &session.read(cx).config;
            if !config.pinned || config.demo {
                continue;
            }
            if store::is_hidden(config, self.pinned_owner_ref()) {
                session.update(cx, |s, cx| s.forget_history(cx));
            } else {
                session.update(cx, |s, cx| s.reload_history(cx));
            }
        }
        let hidden = self.selected.and_then(|i| self.sessions.get(i)).is_some_and(|s| store::is_hidden(&s.read(cx).config, self.pinned_owner_ref()));
        if hidden {
            self.selected = self.leads(cx).first().copied();
        }
    }

    /// The pinned conversation is what's showing.
    fn pinned_visible(&self, cx: &gpui::App) -> bool {
        !self.composing
            && !self.scheduling
            && !self.eventing
            && self.selected.is_some_and(|sel| self.sessions.get(sel).is_some_and(|s| s.read(cx).config.pinned))
    }

    /// Makes the pinned conversation once a kagent controller is known (and, where sign-in is
    /// set up, someone is signed in): the person's assistant. Nothing is started until they write.
    pub(super) fn ensure_pinned(&mut self, cx: &mut Context<Self>) {
        if demo() {
            if self.pinned_ix(cx).is_none() {
                self.add_embers_demo(cx);
            }
            return;
        }
        let Some(owner) = self.pinned_owner_ref().map(|o| o.map(str::to_owned)) else { return };
        if self.pinned_ix(cx).is_some() {
            return;
        }
        let url = self.embers_url(cx);
        if url.is_empty() {
            return;
        }
        let cwd = self.form.cwd.read(cx).value().trim().to_owned();
        self.add_session(store::pinned_config(&url, &cwd, owner.as_deref()), cx);
        self.save(cx);
    }

    /// The demo (`BOTABOT_EMBERS_DEMO=1`): a pinned "Navi" with a few made-up messages, an open
    /// card, a sending card and a mail answer, merged by time. Never saved; nothing is sent.
    fn add_embers_demo(&mut self, cx: &mut Context<Self>) {
        let config = SessionConfig {
            name: "Navi".into(),
            backend: BackendKind::Kagent,
            resume: Some(DEMO_SESSION.into()),
            kagent_agent: store::PINNED_AGENT.into(),
            manual_name: true,
            pinned: true,
            read_only: true,
            demo: true,
            ..Default::default()
        };
        let now = SystemTime::now();
        let ago = |mins: u64| now - Duration::from_secs(mins * 60);
        let session = self.add_session(config, cx);
        session.update(cx, |s, cx| {
            let mut ask = crate::session::tool_entry(
                "demo-ask".into(),
                "mcp__delegate__ask_agent",
                &serde_json::json!({"agent": "kagent/mail", "message": "Did anyone email me today?"}),
            );
            crate::session::settle_tool(
                &mut ask,
                false,
                serde_json::json!({"agent": "kagent/mail", "shown": true, "shown_id": "demo-shown", "message": "The answer was shown to the person."}).to_string(),
            );
            let entries = vec![
                (ago(180), Entry::Notice("Demo: made-up messages, cards and a mail answer (BOTABOT_EMBERS_DEMO=1). Nothing is sent.".into())),
                (ago(30), Entry::User("Did anyone email me today?".into())),
                (ago(29), ask),
                (ago(28), Entry::Assistant("I asked your mail agent; its answer is shown to you above.".into())),
            ];
            let (times, transcript): (Vec<_>, Vec<_>) = entries.into_iter().unzip();
            s.transcript = transcript;
            s.times = times;
            cx.notify();
        });
        let cards = embers::demo_cards();
        // The open card came in overnight; the sending one an hour ago.
        self.embers.first_seen.insert(cards[0].id.clone(), ago(120));
        self.embers.first_seen.insert(cards[1].id.clone(), ago(60));
        self.embers.set(cards);
        self.embers.shown = vec![(DEMO_SESSION.to_owned(), vec![shown::demo_block(DEMO_SESSION, "")])];
    }

    /// Asks the broker for your cards (and names the pinned conversation after your ember). A
    /// failed call keeps the last list.
    pub(super) fn check_embers(&mut self, cx: &mut Context<Self>) {
        if demo() || self.account.is_none() {
            return;
        }
        let url = self.embers_url(cx);
        let epoch = auth::account_epoch();
        self.embers._task = Some(cx.spawn(async move |this, cx| {
            let (result, mine) =
                cx.background_executor().spawn(async move { (embers::cards(&url), embers::mine(&url)) }).await;
            let _ = this.update(cx, |this, cx| {
                // Another person signed in meanwhile: this answer was for the last one.
                if auth::account_epoch() != epoch {
                    return;
                }
                if let Err(e) = &mine {
                    log::info!("embers: your ember's name: {e:#}");
                }
                match result {
                    Ok(list) => {
                        this.embers.error = None;
                        let mine = mine.ok();
                        if let Some(m) = &mine {
                            this.embers.mine = m.clone();
                        }
                        if let (Some(name), Some(ix)) = (pinned_title(mine.as_ref().map(|m| m.as_deref()), &list), this.pinned_ix(cx))
                            && this.sessions[ix].read(cx).config.name != name
                        {
                            this.sessions[ix].update(cx, |s, _| s.config.name = name);
                            this.save(cx);
                        }
                        this.embers.set(list);
                    }
                    Err(e) => {
                        log::info!("embers: {e:#}");
                        this.embers.error = Some(format!("{e:#}"));
                    }
                }
                cx.notify();
            });
        }));
    }

    /// Asks the broker for the mail answers shown in the pinned conversation, its earlier
    /// sessions' too. A failed call keeps the last list.
    pub(super) fn check_shown(&mut self, cx: &mut Context<Self>) {
        if let Some(ix) = self.pinned_ix(cx) {
            self.check_shown_in(ix, cx);
        }
    }

    /// Asks the broker for the mail answers shown in conversation `ix` ([`shown_sessions`]: the
    /// pinned one, or any kagent conversation whose transcript names one). A failed call keeps
    /// the last list.
    pub(super) fn check_shown_in(&mut self, ix: usize, cx: &mut Context<Self>) {
        if demo() || self.account.is_none() {
            return;
        }
        let Some(session) = self.sessions.get(ix) else { return };
        let key = session.entity_id();
        let s = session.read(cx);
        let order = shown_sessions(&s.config, &s.transcript);
        let ask = shown_to_ask(&order, s.config.resume.as_deref(), &self.embers.shown);
        if ask.is_empty() {
            return;
        }
        let url = s.config.kagent_url.clone();
        let epoch = auth::account_epoch();
        let task = cx.spawn(async move |this, cx| {
            // Each session on its own: one that fails is skipped (and asked again next time).
            let results = cx
                .background_executor()
                .spawn(async move { ask.into_iter().map(|s| (shown::list(&url, &s), s)).collect::<Vec<_>>() })
                .await;
            let _ = this.update(cx, |this, cx| {
                if auth::account_epoch() != epoch {
                    return;
                }
                let mut failed = None;
                for (result, session) in results {
                    match result {
                        Ok(list) => match this.embers.shown.iter_mut().find(|(s, _)| *s == session) {
                            Some((_, blocks)) => *blocks = list,
                            None => this.embers.shown.push((session, list)),
                        },
                        Err(e) => {
                            log::info!("shown answers for {session}: {e:#}");
                            failed = Some(format!("{e:#}"));
                        }
                    }
                }
                match failed {
                    Some(e) => this.embers.shown_error.insert(key, e),
                    None => this.embers.shown_error.remove(&key),
                };
                cx.notify();
            });
        });
        self.embers._shown_tasks.insert(key, task);
    }

    /// The pinned conversation is opened: asks for its cards and answers, and again every
    /// [`REFRESH_EVERY`] while it stays open (a new poll replaces, and so stops, an older one).
    pub(super) fn watch_pinned(&mut self, cx: &mut Context<Self>) {
        if !self.pinned_visible(cx) {
            return;
        }
        self.check_embers(cx);
        self.check_shown(cx);
        if demo() {
            return;
        }
        self.embers._poll = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(REFRESH_EVERY).await;
                let open = this
                    .update(cx, |this, cx| {
                        let open = this.pinned_visible(cx);
                        if open {
                            this.check_embers(cx);
                            this.check_shown(cx);
                        }
                        open
                    })
                    .unwrap_or(false);
                if !open {
                    break;
                }
            }
        }));
    }

    /// A turn ended: a mail answer may have been shown in that conversation (the pinned one, or
    /// any kagent conversation whose transcript now names one).
    pub(super) fn pinned_turn_ended(&mut self, session: &Entity<Session>, cx: &mut Context<Self>) {
        if let Some(ix) = self.sessions.iter().position(|s| s == session) {
            self.check_shown_in(ix, cx);
        }
    }

    /// Forgets the last person's cards and answers (the next sign-in asks again).
    pub(super) fn reset_embers(&mut self) {
        if !demo() {
            self.embers = Embers::default();
        }
    }

    /// Start fresh, from the pinned conversation's header: a new session from the next message,
    /// the earlier messages kept above a divider.
    pub(super) fn start_fresh(&mut self, cx: &mut Context<Self>) {
        let Some(ix) = self.pinned_ix(cx) else { return };
        self.sessions[ix].update(cx, |s, cx| s.start_fresh(cx));
        self.save(cx);
        cx.notify();
    }

    fn edit_ember(&mut self, card: &EmberCard, window: &mut Window, cx: &mut Context<Self>) {
        if self.embers.editing.contains_key(&card.id) {
            // Edit again: back to the draft as prepared.
            self.embers.editing.remove(&card.id);
            cx.notify();
            return;
        }
        let text = card.draft_text.clone().unwrap_or_default();
        let editor = cx.new(|cx| {
            let mut t = TextareaState::new(window, cx).auto_grow(4, 16).placeholder("Write the reply");
            t.set_value(text, window, cx);
            t
        });
        window.focus(&editor.focus_handle(cx), cx);
        self.embers.editing.insert(card.id.clone(), (editor, card.draft_hash.clone()));
        self.embers.notes.remove(&card.id);
        cx.notify();
    }

    fn answer_ember(&mut self, card: EmberCard, action: CardAction, cx: &mut Context<Self>) {
        if action == CardAction::Edit || !card_actions(&card).contains(&action) {
            return;
        }
        let edit = self.embers.editing.get(&card.id).map(|(e, seen)| (e.read(cx).value().to_string(), seen.clone()));
        let approve = match action {
            CardAction::Approve => match approve_args(&card, edit.as_ref().map(|(t, s)| (t.as_str(), s.as_str()))) {
                Some(args) => Some(args),
                None => return,
            },
            _ => None,
        };
        if !self.embers.busy.insert(card.id.clone()) {
            return;
        }
        self.embers.notes.remove(&card.id);
        let who = ember_name(&card.ember);
        if demo() {
            self.embers.busy.remove(&card.id);
            let what = match action {
                CardAction::Approve => "approved",
                CardAction::Decline => "declined",
                _ => "dismissed",
            };
            self.embers.settle(&card.id, format!("Demo: {who}'s card {what}. Nothing was sent."));
            cx.notify();
            return;
        }
        let url = self.embers_url(cx);
        let epoch = auth::account_epoch();
        let id = card.id.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    match approve {
                        Some((seen, text)) => embers::approve(&url, &id, &seen, text.as_deref()),
                        None if action == CardAction::Decline => embers::decline(&url, &id),
                        None => embers::dismiss(&url, &id),
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if auth::account_epoch() != epoch {
                    return;
                }
                let e = &mut this.embers;
                e.busy.remove(&card.id);
                match result {
                    Ok(Reply::Done) => {
                        let what = match (action, card.channel) {
                            (CardAction::Dismiss, _) => format!("Dismissed. Check your Sent Items for whether {who}'s reply went."),
                            (CardAction::Decline, _) => format!("Declined. {who}'s hold and draft are removed."),
                            (_, Channel::Mail) => format!("Sent {who}'s reply by mail. The hold stays on your calendar."),
                            (_, Channel::Chat) => format!("Sent {who}'s reply in the chat."),
                        };
                        e.settle(&card.id, what);
                    }
                    Ok(Reply::DraftChanged) => {
                        // Show the new draft, to look at before approving again.
                        e.editing.remove(&card.id);
                        e.notes.insert(card.id.clone(), format!("{who} changed the reply since you looked. Here's the new one; nothing was sent."));
                        this.check_embers(cx);
                    }
                    Ok(Reply::MaybeSent) => {
                        // Shown as Sending at once (its own line says it may have gone, with
                        // Dismiss), and the broker's list is asked again.
                        e.editing.remove(&card.id);
                        if let Some(c) = e.list.iter_mut().find(|c| c.id == card.id) {
                            c.state = "sending".into();
                        }
                        this.check_embers(cx);
                    }
                    Ok(Reply::Refused(why)) => {
                        e.notes.insert(card.id.clone(), format!("Not done: {}", one_line(&why, SUMMARY_MAX)));
                        this.check_embers(cx);
                    }
                    Ok(Reply::SignIn(_)) => {
                        e.needs_sign_in = true;
                        e.notes.insert(card.id.clone(), "Not sent: sign in to Botabot again (below), then approve again.".into());
                    }
                    Err(err) => {
                        log::info!("embers: {err:#}");
                        e.notes.insert(card.id.clone(), format!("Couldn't reach the broker: {err:#}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Use this: the broker records that the session has read mail and gives the answer, which
    /// then goes into that session (only) as the person's message.
    fn use_shown(&mut self, block: ShownBlock, cx: &mut Context<Self>) {
        // The conversation the answer was shown in, while that session is its current one.
        let Some(ix) = self.sessions.iter().position(|s| {
            let c = &s.read(cx).config;
            c.backend == BackendKind::Kagent && can_use(&block.session, c.resume.as_deref())
        }) else {
            return;
        };
        let session = self.sessions[ix].clone();
        if !can_use(&block.session, session.read(cx).config.resume.as_deref()) || !self.embers.using.insert(block.id.clone()) {
            return;
        }
        self.embers.shown_notes.remove(&block.id);
        if demo() {
            self.embers.using.remove(&block.id);
            if let Some(message) = use_this(&block.session, session.read(cx).config.resume.as_deref(), &block.text) {
                session.update(cx, |s, cx| s.show_demo_prompt(message, cx));
                self.embers.used.insert(block.id);
            }
            cx.notify();
            return;
        }
        let url = session.read(cx).config.kagent_url.clone();
        let epoch = auth::account_epoch();
        let id = block.id.clone();
        cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move { shown::use_block(&url, &id) }).await;
            let _ = this.update(cx, |this, cx| {
                this.embers.using.remove(&block.id);
                if auth::account_epoch() != epoch {
                    return;
                }
                let text = match result {
                    Ok(text) => text,
                    Err(e) => {
                        log::info!("use this: {e:#}");
                        this.embers.shown_notes.insert(block.id.clone(), format!("Couldn't use it: {e:#}"));
                        cx.notify();
                        return;
                    }
                };
                // Started fresh meanwhile: the answer stays out of the new session.
                let current = session.read(cx).config.resume.clone();
                let Some(message) = use_this(&block.session, current.as_deref(), &text) else {
                    this.embers.shown_notes.insert(block.id.clone(), "Not sent: this conversation was started fresh.".into());
                    cx.notify();
                    return;
                };
                if session.update(cx, |s, cx| s.send_prompt_with(message.clone(), message, cx)) {
                    this.embers.used.insert(block.id.clone());
                } else {
                    this.embers.shown_notes.insert(block.id.clone(), "Not sent yet: answer the agent's question first, then Use this again.".into());
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// An approve couldn't get a fresh approval token (signed out, or Entra wants a new sign-in):
    /// the offer to sign in again. Approve sends from you with that token alone, never your
    /// Microsoft 365 link.
    pub(super) fn render_embers_link(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.embers.needs_sign_in {
            return None;
        }
        let busy = self.signing_in;
        Some(
            div()
                .mx_5()
                .mb_3()
                .p_3()
                .rounded_lg()
                .border_1()
                .flex()
                .flex_col()
                .gap_2()
                .text_sm()
                .border_color(theme::accent())
                .bg(theme::with_alpha(theme::accent(), 0.08))
                .child(div().font_weight(FontWeight::SEMIBOLD).child("Sign in again to approve"))
                .child(div().text_color(theme::text_muted()).child("Approved replies go out from you, so Botabot asks Microsoft for a fresh sign-in each time."))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            // A finished sign-in starts the embers afresh (reset_embers).
                            button("embers-sign-in", if busy { "Waiting for Microsoft…" } else { "Sign in" }, Kind::Primary)
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.sign_in(cx))),
                        )
                        .when(busy, |d| d.child(div().text_xs().text_color(theme::text_faint()).child("Finish signing in in your browser.")))
                        .when_some(self.auth_error.clone(), |d, e| d.child(div().text_xs().text_color(theme::red()).child(e))),
                )
                .into_any_element(),
        )
    }

    /// The cards waiting in the pinned conversation (its sidebar count).
    pub(super) fn cards_waiting(&self) -> usize {
        self.embers.list.len()
    }

    /// The pinned conversation's inline items, each with when it sits: cards, settled cards' lines,
    /// mail answers, and a line when the broker couldn't be asked.
    pub(super) fn pinned_inline(&self, ix: usize, cx: &mut Context<Self>) -> Vec<(SystemTime, AnyElement)> {
        let now = SystemTime::now();
        let tz = jiff::tz::TimeZone::system();
        let mut out: Vec<(SystemTime, AnyElement)> = Vec::new();
        for card in &self.embers.list {
            let at = card_time(card, self.embers.first_seen.get(&card.id).copied()).unwrap_or(now);
            out.push((at, self.render_ember_card(card, &tz, cx)));
        }
        for (at, line) in &self.embers.settled {
            out.push((*at, div().text_xs().text_color(theme::green()).child(SharedString::from(line.clone())).into_any_element()));
        }
        if let Some(e) = &self.embers.error {
            let what = cards_error(self.embers.mine.as_deref(), &self.embers.list);
            out.push((now, div().text_xs().text_color(theme::red()).child(SharedString::from(format!("{what}: {e}"))).into_any_element()));
        }
        out.extend(self.shown_inline(ix, cx));
        out
    }

    /// Conversation `ix`'s mail answers ([`shown_sessions`]), each with when it sits, and a line
    /// when the broker couldn't be asked. Drawn by the app, never put in the transcript.
    pub(super) fn shown_inline(&self, ix: usize, cx: &mut Context<Self>) -> Vec<(SystemTime, AnyElement)> {
        let now = SystemTime::now();
        let Some(session) = self.sessions.get(ix) else { return Vec::new() };
        let key = session.entity_id();
        let (current, sessions, results) = {
            let s = session.read(cx);
            let results: Vec<(SystemTime, String)> = s
                .transcript
                .iter()
                .zip(&s.times)
                .filter_map(|(e, at)| match e {
                    Entry::Tool { result: Some((_, text)), .. } if text.contains("shown_id") => Some((*at, text.clone())),
                    _ => None,
                })
                .collect();
            (s.config.resume.clone(), shown_sessions(&s.config, &s.transcript), results)
        };
        let mut out: Vec<(SystemTime, AnyElement)> = Vec::new();
        let blocks = self.embers.shown.iter().filter(|(s, _)| sessions.contains(s)).flat_map(|(_, b)| b);
        for block in blocks {
            let at = block_time(block, &results).unwrap_or(now);
            out.push((at, self.render_shown_block(block, current.as_deref(), cx)));
        }
        if let Some(e) = self.embers.shown_error.get(&key) {
            let line = format!("Couldn't load the mail answers: {e}");
            out.push((now, div().text_xs().text_color(theme::red()).child(SharedString::from(line)).into_any_element()));
        }
        out
    }

    fn render_ember_card(&self, card: &EmberCard, tz: &jiff::tz::TimeZone, cx: &mut Context<Self>) -> AnyElement {
        let who = ember_name(&card.ember);
        let sending = embers::is_sending(card);
        let editor = self.embers.editing.get(&card.id).map(|(e, _)| e.clone()).filter(|_| !sending);
        let busy = self.embers.busy.contains(&card.id);
        let edit_text = editor.as_ref().map(|e| e.read(cx).value().to_string());
        let edit_seen = self.embers.editing.get(&card.id).map(|(_, seen)| seen.clone());
        let can_send = !busy && approve_args(card, edit_text.as_deref().zip(edit_seen.as_deref())).is_some();
        let note = self.embers.notes.get(&card.id).cloned();
        let hold = card.hold.as_ref().map(|h| match embers::hold_label(h, tz) {
            Some(when) => format!("Hold: {when}"),
            None => "Hold: placed on your calendar".to_owned(),
        });
        let channel = match card.channel {
            Channel::Mail => "Mail",
            Channel::Chat => "Chat",
        };
        let body: AnyElement = match (&editor, &card.draft_text) {
            (Some(e), _) => div().child(Textarea::new(e)).into_any_element(),
            (None, Some(text)) => div()
                .pl_3()
                .border_l_2()
                .border_color(theme::border())
                .text_color(theme::text_muted())
                .children(plain_lines(text).into_iter().map(|l| div().min_h(px(16.)).child(SharedString::from(l))))
                .into_any_element(),
            (None, None) if sending => div().into_any_element(),
            (None, None) => div().text_xs().text_color(theme::yellow()).child("Open the draft to edit it before approving").into_any_element(),
        };
        let id = |what: &str| SharedString::from(format!("ember-{what}-{}", card.id));
        let mut actions = div().flex().items_center().gap_2();
        for &action in card_actions(card) {
            let c = card.clone();
            actions = actions.child(match action {
                CardAction::Approve => {
                    let label = if editor.is_some() { "Approve edited reply" } else { "Approve" };
                    let b = button(id("approve"), label, Kind::Primary);
                    if can_send {
                        b.on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.answer_ember(c.clone(), CardAction::Approve, cx)))
                    } else {
                        b.opacity(0.5).cursor_default()
                    }
                }
                CardAction::Edit => button(id("edit"), if editor.is_some() { "Undo edit" } else { "Edit" }, Kind::Ghost)
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| this.edit_ember(&c, window, cx))),
                CardAction::Decline | CardAction::Dismiss => {
                    let label = if action == CardAction::Decline { "Decline" } else { "Dismiss" };
                    let kind = if action == CardAction::Decline { Kind::Danger } else { Kind::Ghost };
                    button(id(label), label, kind).when(!busy, |b| {
                        b.on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.answer_ember(c.clone(), action, cx)))
                    })
                }
            });
        }
        let actions = actions.when(busy, |d| d.child(div().text_xs().text_color(theme::text_faint()).child(if sending { "Dismissing…" } else { "Sending…" })));
        let tint = if sending { theme::yellow() } else { theme::accent() };
        div()
            .p_3()
            .rounded_lg()
            .border_1()
            .border_color(tint)
            .bg(theme::with_alpha(tint, 0.08))
            .flex()
            .flex_col()
            .gap_2()
            .text_sm()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(SharedString::from(format!("{who}, on its own"))))
                    .child(div().px_2().rounded_md().text_xs().bg(theme::tool_bg()).text_color(theme::text_muted()).child(channel)),
            )
            .child(div().child(SharedString::from(one_line(&card.summary, SUMMARY_MAX))))
            .when_some(hold, |d, h| d.child(div().text_xs().text_color(theme::accent()).child(SharedString::from(h))))
            .child(body)
            .when(sending, |d| d.child(div().text_color(theme::yellow()).child(MAYBE_SENT_LINE)))
            .child(actions)
            .when_some(note, |d, n| d.child(div().text_xs().text_color(theme::red()).child(SharedString::from(n))))
            .into_any_element()
    }

    fn render_shown_block(&self, block: &ShownBlock, current: Option<&str>, cx: &mut Context<Self>) -> AnyElement {
        let usable = can_use(&block.session, current);
        let (using, used) = (self.embers.using.contains(&block.id), self.embers.used.contains(&block.id));
        let note = self.embers.shown_notes.get(&block.id).cloned();
        let b = block.clone();
        let action: AnyElement = if used {
            div().text_xs().text_color(theme::text_faint()).child("Used in this conversation").into_any_element()
        } else if !usable {
            div().text_xs().text_color(theme::text_faint()).child("From before this conversation was started fresh").into_any_element()
        } else {
            button(SharedString::from(format!("shown-use-{}", block.id)), if using { "Using…" } else { "Use this" }, Kind::Primary)
                .when(!using, |d| d.on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.use_shown(b.clone(), cx))))
                .into_any_element()
        };
        div()
            .p_3()
            .rounded_lg()
            .border_1()
            .border_color(theme::border())
            .bg(theme::tool_bg())
            .flex()
            .flex_col()
            .gap_2()
            .text_sm()
            .child(div().font_weight(FontWeight::SEMIBOLD).child("From your mail"))
            .child(
                div()
                    .text_color(theme::text_muted())
                    .children(plain_lines(&block.text).into_iter().map(|l| div().min_h(px(16.)).child(SharedString::from(l)))),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(action)
                    .when(usable && !used, |d| {
                        d.child(div().text_xs().text_color(theme::text_faint()).child("Your assistant hasn't seen this. Use this gives it to the assistant."))
                    }),
            )
            .when_some(note, |d, n| d.child(div().text_xs().text_color(theme::red()).child(SharedString::from(n))))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(draft: Option<&str>) -> EmberCard {
        EmberCard {
            id: "c".into(),
            ember: "navi".into(),
            draft_text: draft.map(Into::into),
            draft_hash: embers::draft_hash(draft),
            state: "open".into(),
            ..Default::default()
        }
    }

    #[test]
    fn approve_needs_something_to_send() {
        // A mail draft the broker has no text for: only once it's been written in Edit.
        assert_eq!(to_send(&card(None), None), None);
        assert_eq!(to_send(&card(None), Some("  \n")), None);
        assert_eq!(to_send(&card(None), Some("Tuesday works.")), Some(Some("Tuesday works.".into())));
        // As shown, or as edited.
        assert_eq!(to_send(&card(Some("Friday?")), None), Some(None));
        assert_eq!(to_send(&card(Some("Friday?")), Some("Friday at 3?")), Some(Some("Friday at 3?".into())));
    }

    #[test]
    fn approve_says_which_draft_was_seen() {
        let c = card(Some("Friday?"));
        // As shown: the draft as listed.
        assert_eq!(approve_args(&c, None), Some((c.draft_hash.clone(), None)));
        // Edited: the draft the edit started from, even if a newer one is listed now.
        let newer = EmberCard { draft_text: Some("Friday at 4?".into()), draft_hash: embers::draft_hash(Some("Friday at 4?")), ..c.clone() };
        assert_eq!(approve_args(&newer, Some(("Friday at 3?", &c.draft_hash))), Some((c.draft_hash.clone(), Some("Friday at 3?".into()))));
        // Nothing to send yet, and never for a sending card.
        assert_eq!(approve_args(&card(None), None), None);
        assert_eq!(approve_args(&EmberCard { state: "sending".into(), ..c }, None), None);
    }

    #[test]
    fn sending_card_offers_only_dismiss() {
        let open = card(Some("Friday?"));
        assert_eq!(card_actions(&open), &[CardAction::Approve, CardAction::Edit, CardAction::Decline]);
        let sending = EmberCard { state: "sending".into(), ..open };
        assert_eq!(card_actions(&sending), &[CardAction::Dismiss]);
        assert_eq!(MAYBE_SENT_LINE, "This may have been sent — check your Sent Items");
    }

    /// Mail answers draw in any kagent conversation whose transcript names one (a tool result
    /// with `shown_id`), not only the pinned one; Use this keys on that conversation's current
    /// session.
    #[test]
    fn shown_blocks_draw_in_any_conversation() {
        let tool = |text: &str| Entry::Tool {
            id: "t1".into(),
            name: "ask mail".into(),
            summary: String::new(),
            result: Some((false, text.into())),
            step: Default::default(),
        };
        let named = vec![Entry::User("what came from Dana?".into()), tool(r#"{"shown":true,"shown_id":"abc123"}"#)];
        let plain = vec![Entry::User("hi".into()), tool("ok")];
        let config = |pinned: bool, backend: BackendKind| SessionConfig {
            backend,
            pinned,
            resume: Some("ctx-2".into()),
            earlier: if pinned { vec!["ctx-1".into()] } else { Vec::new() },
            ..Default::default()
        };
        // Any kagent conversation that was shown an answer: its current session.
        assert_eq!(shown_sessions(&config(false, BackendKind::Kagent), &named), vec!["ctx-2".to_owned()]);
        // None named: nothing to ask (no call for every conversation).
        assert!(shown_sessions(&config(false, BackendKind::Kagent), &plain).is_empty());
        // Not kagent: never.
        assert!(shown_sessions(&config(false, BackendKind::ClaudeCli), &named).is_empty());
        // The pinned one: always, its earlier sessions too.
        assert_eq!(shown_sessions(&config(true, BackendKind::Kagent), &plain), vec!["ctx-1".to_owned(), "ctx-2".to_owned()]);
        // Not started yet: nothing.
        let fresh = SessionConfig { resume: None, ..config(false, BackendKind::Kagent) };
        assert!(shown_sessions(&fresh, &named).is_empty());
        // Use this in that conversation: only its current session's answers.
        assert!(can_use("ctx-2", config(false, BackendKind::Kagent).resume.as_deref()));
        assert!(!can_use("ctx-1", config(false, BackendKind::Kagent).resume.as_deref()));
    }

    #[test]
    fn use_this_prefixes_and_sends() {
        let text = "Two mails from Dana today.";
        assert_eq!(use_this("ctx-2", Some("ctx-2"), text).as_deref(), Some("From my mail:\n\nTwo mails from Dana today."));
        // Only into the session it was shown in: not an earlier one (started fresh since), not
        // before the conversation has one.
        assert_eq!(use_this("ctx-1", Some("ctx-2"), text), None);
        assert_eq!(use_this("ctx-1", None, text), None);
        assert_eq!(use_this("", None, text), None);
        assert!(can_use("ctx-2", Some("ctx-2")) && !can_use("ctx-1", Some("ctx-2")));
    }

    #[test]
    fn inline_items_merge_by_time() {
        let t = |s: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(s);
        // Entries at 10, 20, 20, 30; inline at 25, 5, 20, 40.
        let got = merge_by_time(&[t(10), t(20), t(20), t(30)], &[t(25), t(5), t(20), t(40)]);
        use Slot::*;
        assert_eq!(got, vec![Inline(1), Entry(0), Entry(1), Entry(2), Inline(2), Inline(0), Entry(3), Inline(3)]);
        // The entries keep their own order even when their times don't (a replay, then live):
        // an item goes before the first one later than it.
        assert_eq!(merge_by_time(&[t(30), t(10)], &[t(20)]), vec![Inline(0), Entry(0), Entry(1)]);
        assert_eq!(merge_by_time(&[t(10), t(5), t(30)], &[t(20)]), vec![Entry(0), Entry(1), Inline(0), Entry(2)]);
        assert_eq!(merge_by_time(&[], &[t(2), t(1)]), vec![Inline(1), Inline(0)]);
    }

    #[test]
    fn a_mail_answer_sits_at_its_step() {
        let t = |s: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(s);
        let block = ShownBlock { id: "abc123".into(), created: "1970-01-01T00:01:40Z".into(), ..Default::default() };
        let results = vec![(t(50), r#"{"shown":true,"shown_id":"abc123"}"#.to_owned())];
        assert_eq!(block_time(&block, &results), Some(t(50)));
        // No step names it: when the broker recorded it.
        assert_eq!(block_time(&block, &[]), Some(t(100)));
        assert_eq!(block_time(&ShownBlock { created: "soon".into(), ..block }, &[]), None);
    }

    #[test]
    fn pinned_is_named_after_the_ember() {
        // The broker's word first; the cards only when it couldn't be asked.
        assert_eq!(pinned_title(Some(Some("navi")), &[]).as_deref(), Some("Navi"));
        assert_eq!(pinned_title(Some(None), &[card(None)]).as_deref(), Some("Assistant"));
        assert_eq!(pinned_title(None, &[card(None)]).as_deref(), Some("Navi"));
        assert_eq!(pinned_title(None, &[]), None);
        assert_eq!(pinned_name(&[card(None)]).as_deref(), Some("Navi"));
        assert_eq!(pinned_name(&[]), None);
        assert_eq!(pinned_name(&[EmberCard { ember: " ".into(), ..card(None) }]), None);
    }

    #[test]
    fn a_card_sits_when_it_was_made() {
        let t = |s: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(s);
        let made = EmberCard { created: Some("1970-01-01T00:01:40Z".into()), ..card(None) };
        assert_eq!(card_time(&made, Some(t(500))), Some(t(100)));
        // Not said (an older card), or unreadable: when it was first listed.
        assert_eq!(card_time(&card(None), Some(t(500))), Some(t(500)));
        assert_eq!(card_time(&EmberCard { created: Some("soon".into()), ..card(None) }, Some(t(500))), Some(t(500)));
    }

    #[test]
    fn earlier_sessions_answers_are_asked_once() {
        let ids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let sessions = ids(&["ctx-1", "ctx-2", "ctx-3"]);
        // Nothing read yet: all of them.
        assert_eq!(shown_to_ask(&sessions, Some("ctx-3"), &[]), sessions);
        // ctx-1 read, ctx-2 failed last time: ctx-2 again, and the current one always.
        let have = vec![("ctx-1".to_owned(), vec![]), ("ctx-3".to_owned(), vec![])];
        assert_eq!(shown_to_ask(&sessions, Some("ctx-3"), &have), ids(&["ctx-2", "ctx-3"]));
    }

    #[test]
    fn refresh_errors_name_the_ember() {
        assert_eq!(cards_error(Some("lumen"), &[]), "Couldn't refresh Lumen's cards");
        assert_eq!(cards_error(None, &[card(None)]), "Couldn't refresh Navi's cards");
        assert_eq!(cards_error(None, &[]), "Couldn't refresh your ember's cards");
    }

    #[test]
    fn names_and_drafts_are_plain() {
        assert_eq!(ember_name("navi"), "Navi");
        assert_eq!(ember_name("na\u{202E}vi\nApp:"), "Navi App:");
        assert_eq!(ember_name(""), "Your ember");
        assert_eq!(plain_lines("Hi Dana,\n\nTuesday\u{200B} works."), vec!["Hi Dana,", "", "Tuesday⟨U+200B⟩ works."]);
    }
}
