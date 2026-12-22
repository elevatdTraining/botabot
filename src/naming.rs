//! Conversation names: chosen by namer (Haiku, behind the kagent gateway) after the person's first
//! and second message, never over a name the person gave, and on demand ("Name these for me") for
//! older conversations still under a placeholder.
//!
//! A conversation in the sidebar can be several kagent sessions (one per agent). Its name goes on
//! every member (locally and kagent's `rename_session`); meter's [`Meta`] lives on the lead's
//! context (the first member with one). Read-only views of another agent's work are never named.
//!
//! Everything here blocks on the network: callers run it off the UI thread, after the turn, and
//! only log failures. Names are untrusted text, shown as plain text, capped by [`clean_name`].

use std::time::{Duration, SystemTime};

use crate::backend::kagent;
pub use crate::backend::kagent::Meta;

/// The longest name kept, in characters (namer's own cap is 60; a typed name may be longer).
pub const MAX_NAME_CHARS: usize = 80;

/// The gap between two namings of "Name these for me": namer takes 10 a minute per person.
pub const BATCH_SPACING: Duration = Duration::from_millis(6_500);

/// How long "Name these for me" waits after namer says it's had enough this minute.
pub const RATE_LIMIT_PAUSE: Duration = Duration::from_secs(61);

/// Whether to ask for a name now, after the person's `turns_done`-th message: only after the
/// first and the second, once each, and never once the person named the conversation.
pub fn should_name(meta: &Meta, turns_done: u32) -> bool {
    !meta.manual_name && (1..=2).contains(&turns_done) && u32::from(meta.named_turns) < turns_done
}

/// A name nobody chose: the new-conversation placeholder, the form's `session-N`, kagent's
/// `Session <id>`, a word like "new" or "test", or the conversation's agents' names (`assistant`,
/// `assistant + forge`, or as the app shows them, `Assistant + Forge`). "Name these for me"
/// offers to replace these.
pub fn is_placeholder(name: &str, agents: &[String]) -> bool {
    let n = name.trim().to_lowercase();
    if n.is_empty() || n == crate::fleet::NEW_CONVERSATION.to_lowercase() {
        return true;
    }
    if ["new", "untitled", "test", "tester", "testing", "conversation", "new session"].contains(&n.as_str()) {
        return true;
    }
    if let Some(num) = n.strip_prefix("session-")
        && !num.is_empty()
        && num.chars().all(|c| c.is_ascii_digit())
    {
        return true;
    }
    if let Some(id) = n.strip_prefix("session ")
        && (1..=8).contains(&id.len())
        && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
    {
        return true;
    }
    let short = |a: &str| a.rsplit('/').next().unwrap_or(a).trim().to_lowercase();
    // The raw name part and the human form the app shows ("k8s-helper", "k8s helper").
    let shorts: Vec<String> = agents
        .iter()
        .flat_map(|a| [short(a), crate::agents::human_agent(a).to_lowercase()])
        .filter(|s| !s.is_empty())
        .collect();
    if shorts.is_empty() {
        return false;
    }
    let parts: Vec<String> = n.split('+').map(|p| p.trim().to_owned()).collect();
    agents.iter().any(|a| a.trim().to_lowercase() == n) || parts.iter().all(|p| shorts.contains(p))
}

/// Whether "Name these for me" names a conversation: under a placeholder, never named by the
/// person, known to kagent (it has a context), and the person has said something in it.
pub fn batch_candidate(name: &str, agents: &[String], manual: bool, has_context: bool, has_messages: bool) -> bool {
    !manual && has_context && has_messages && is_placeholder(name, agents)
}

/// A name fit to show: control and format characters gone, whitespace collapsed, at most
/// [`MAX_NAME_CHARS`]. None when nothing is left.
pub fn clean_name(raw: &str) -> Option<String> {
    let kept: String = raw
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| !c.is_control() && !is_format(*c))
        .collect();
    let words = kept.split_whitespace().collect::<Vec<_>>().join(" ");
    let capped: String = words.chars().take(MAX_NAME_CHARS).collect();
    let capped = capped.trim().to_owned();
    (!capped.is_empty()).then_some(capped)
}

/// Invisible characters that can reorder or hide text (bidi controls, zero-width marks).
fn is_format(c: char) -> bool {
    matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{FEFF}' | '\u{00AD}')
}

/// A message Botabot sent on the person's behalf ([`crate::session::Session::send_auto`]), told
/// apart by its exact text, live and in kagent's history alike: it's not the person's, so it
/// neither counts as a turn nor goes to namer. Every automatic message must be listed here.
pub fn is_automatic(text: &str) -> bool {
    text.trim() == crate::backend::confirm::CONFIRMED
}

/// The person's messages in the order they were sent: blank and automatic ones left out.
pub fn person_messages(mut timed: Vec<(SystemTime, String)>) -> Vec<String> {
    timed.sort_by_key(|(at, _)| *at);
    timed
        .into_iter()
        .map(|(_, t)| t.trim().to_owned())
        .filter(|t| !t.is_empty() && !is_automatic(t))
        .collect()
}

/// Whether naming after a turn may replace the conversation's current name: not one the person
/// gave, and either a placeholder or one namer gave (`auto_named`). A name kept from before
/// names were tracked (typed in the form) is left alone.
pub fn may_auto_name(name: &str, agents: &[String], manual: bool, auto_named: bool) -> bool {
    !manual && (auto_named || is_placeholder(name, agents))
}

/// After the person's `turns_done`-th message: asks namer for a name when [`should_name`] says
/// so, and records the turn in meter. `local_manual`: the person named it in this app (before
/// meter knew the conversation), which meter is told instead. `Ok(None)`: keep the current name.
pub fn auto_name(
    kagent_url: &str,
    token: Option<&str>,
    lead_ctx: &str,
    turns_done: u32,
    messages: &[String],
    local_manual: bool,
) -> anyhow::Result<Option<String>> {
    let meta = kagent::meta(kagent_url, token, lead_ctx)?;
    if local_manual {
        if !meta.manual_name {
            kagent::put_meta(kagent_url, token, lead_ctx, &Meta { manual_name: true, ..meta })?;
        }
        return Ok(None);
    }
    if !should_name(&meta, turns_done) || messages.is_empty() {
        return Ok(None);
    }
    let Some(name) = kagent::name_conversation(kagent_url, token, lead_ctx, messages)?.as_deref().and_then(clean_name) else {
        return Ok(None);
    };
    // The person may have renamed it (here or elsewhere) while namer thought: their name wins,
    // and manual_name is never written back as false.
    let now = kagent::meta(kagent_url, token, lead_ctx)?;
    if now.manual_name {
        return Ok(None);
    }
    let named_turns = u8::try_from(turns_done).unwrap_or(u8::MAX).max(now.named_turns);
    kagent::put_meta(kagent_url, token, lead_ctx, &Meta { manual_name: false, named_turns, ..now })?;
    Ok(Some(name))
}

/// "Name these for me" for one conversation: namer's name unless meter says the person named it.
pub fn suggest(kagent_url: &str, token: Option<&str>, lead_ctx: &str, messages: &[String]) -> anyhow::Result<Option<String>> {
    if messages.is_empty() || kagent::meta(kagent_url, token, lead_ctx)?.manual_name {
        return Ok(None);
    }
    Ok(kagent::name_conversation(kagent_url, token, lead_ctx, messages)?.as_deref().and_then(clean_name))
}

/// Puts `name` on every kagent session of the conversation; `manual` (the person typed it) also
/// marks the lead's [`Meta`] so it's never named automatically again. Every step is tried; the
/// first failure is returned.
pub fn rename(
    kagent_url: &str,
    token: Option<&str>,
    contexts: &[String],
    lead_ctx: Option<&str>,
    name: &str,
    manual: bool,
) -> anyhow::Result<()> {
    let mut first_err = None;
    for ctx in contexts {
        if let Err(e) = kagent::rename_session(kagent_url, token, ctx, name) {
            first_err.get_or_insert(e);
        }
    }
    if manual && let Some(lead) = lead_ctx {
        // The PUT writes both naming fields (never the star): keep the count when it can be read.
        let meta = kagent::meta(kagent_url, token, lead).unwrap_or(Meta { manual_name: false, named_turns: 2, starred: false });
        if !meta.manual_name
            && let Err(e) = kagent::put_meta(kagent_url, token, lead, &Meta { manual_name: true, ..meta })
        {
            first_err.get_or_insert(e);
        }
    }
    first_err.map_or(Ok(()), Err)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    pub(crate) type Log = Arc<Mutex<Vec<(String, String, Value)>>>;

    /// A one-connection-at-a-time HTTP server: records (method, path, JSON body) and answers
    /// with `respond`'s (status, body).
    pub(crate) fn mock(respond: impl Fn(&str, &str, &Value) -> (u16, String) + Send + 'static) -> (String, Log) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let log: Log = Arc::default();
        let seen = log.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let mut parts = line.split_whitespace();
                let (method, path) = (parts.next().unwrap_or("").to_owned(), parts.next().unwrap_or("").to_owned());
                let mut len = 0;
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).unwrap();
                    if h.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = h.split_once(':')
                        && k.eq_ignore_ascii_case("content-length")
                    {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0; len];
                reader.read_exact(&mut body).unwrap();
                let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let (status, reply) = respond(&method, &path, &body);
                seen.lock().unwrap().push((method, path, body));
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
            }
        });
        (url, log)
    }

    fn mcp_ok() -> String {
        json!({"jsonrpc": "2.0", "id": 1, "result": {"content": [], "structuredContent": {}}}).to_string()
    }

    fn meter(meta: Meta, name: Option<&'static str>) -> (String, Log) {
        mock(move |method, path, _| match (method, path) {
            ("GET", p) if p.starts_with("/conversation-meta/") => (200, serde_json::to_string(&meta).unwrap()),
            ("PUT", p) if p.starts_with("/conversation-meta/") => (204, String::new()),
            ("POST", "/namer") => (200, json!({"name": name}).to_string()),
            ("POST", "/mcp") => (200, mcp_ok()),
            _ => (404, r#"{"error":"not found"}"#.into()),
        })
    }

    fn calls(log: &Log) -> Vec<(String, String)> {
        log.lock().unwrap().iter().map(|(m, p, _)| (m.clone(), p.clone())).collect()
    }

    fn msgs(m: &[&str]) -> Vec<String> {
        m.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn should_name_table() {
        let m = |manual_name, named_turns| Meta { manual_name, named_turns, starred: false };
        assert!(should_name(&m(false, 0), 1), "turn 1");
        assert!(should_name(&m(false, 1), 2), "turn 2");
        assert!(should_name(&m(false, 0), 2), "turn 2, turn 1 never named");
        assert!(!should_name(&m(false, 2), 3), "turn 3");
        assert!(!should_name(&m(false, 0), 3), "turn 3, never named");
        assert!(!should_name(&m(false, 1), 1), "turn 1 again");
        assert!(!should_name(&m(false, 0), 0), "no turn yet");
        assert!(!should_name(&m(true, 0), 1), "manual: never");
        assert!(!should_name(&m(true, 1), 2), "manual: never");
    }

    #[test]
    fn rename_marks_manual() {
        let (url, log) = meter(Meta { manual_name: false, named_turns: 1, starred: false }, None);
        rename(&url, None, &msgs(&["c1", "c2"]), Some("c1"), "Quarterly report", true).unwrap();
        let log = log.lock().unwrap();
        let renames: Vec<&Value> = log.iter().filter(|(m, p, _)| m == "POST" && p == "/mcp").map(|(_, _, b)| b).collect();
        assert_eq!(renames.len(), 2, "every member renamed");
        assert_eq!(renames[0]["params"]["name"], "rename_session");
        assert_eq!(renames[0]["params"]["arguments"], json!({"session_id": "c1", "name": "Quarterly report"}));
        assert_eq!(renames[1]["params"]["arguments"]["session_id"], "c2");
        let put = log.iter().find(|(m, _, _)| m == "PUT").expect("meta PUT");
        assert_eq!(put.1, "/conversation-meta/c1");
        assert_eq!(put.2, json!({"manual_name": true, "named_turns": 1}));
    }

    #[test]
    fn naming_writes_leave_the_star_alone() {
        let (url, log) = meter(Meta { manual_name: false, named_turns: 1, starred: true }, Some("Trip"));
        assert_eq!(auto_name(&url, None, "c1", 2, &msgs(&["a", "b"]), false).unwrap().as_deref(), Some("Trip"));
        rename(&url, None, &msgs(&["c1"]), Some("c1"), "Mine", true).unwrap();
        let (url2, log2) = meter(Meta { manual_name: false, named_turns: 0, starred: true }, None);
        auto_name(&url2, None, "c1", 1, &msgs(&["a"]), true).unwrap();
        let puts: Vec<Value> = log
            .lock()
            .unwrap()
            .iter()
            .chain(log2.lock().unwrap().iter())
            .filter(|(m, _, _)| m == "PUT")
            .map(|(_, _, b)| b.clone())
            .collect();
        assert_eq!(puts.len(), 3, "{puts:?}");
        // Only the naming fields: meter keeps the star as it is.
        assert!(puts.iter().all(|b| b.get("starred").is_none()), "{puts:?}");
    }

    #[test]
    fn automatic_rename_leaves_meta_alone() {
        let (url, log) = meter(Meta::default(), None);
        rename(&url, None, &msgs(&["c1"]), Some("c1"), "Trip plans", false).unwrap();
        assert_eq!(calls(&log), vec![("POST".into(), "/mcp".into())]);
    }

    #[test]
    fn namer_null_keeps_name() {
        let (url, log) = meter(Meta::default(), None);
        assert_eq!(auto_name(&url, None, "c1", 1, &msgs(&["hi"]), false).unwrap(), None);
        assert!(!calls(&log).iter().any(|(m, _)| m == "PUT"), "nothing recorded for no name");
    }

    #[test]
    fn auto_name_names_and_records_the_turn() {
        let (url, log) = meter(Meta { manual_name: false, named_turns: 1, starred: false }, Some("  Trip\u{202E} to Lisbon\n"));
        let long = "x".repeat(5000);
        let name = auto_name(&url, None, "c1", 2, &[long, "second".into(), "third".into()], false).unwrap();
        assert_eq!(name.as_deref(), Some("Trip to Lisbon"));
        let log = log.lock().unwrap();
        let namer = log.iter().find(|(_, p, _)| p == "/namer").unwrap();
        assert_eq!(namer.2["context"], "c1");
        let sent = namer.2["messages"].as_array().unwrap();
        assert_eq!(sent.len(), 2, "first and second only");
        assert_eq!(sent[0].as_str().unwrap().chars().count(), kagent::NAMER_MESSAGE_CHARS);
        let put = log.iter().find(|(m, _, _)| m == "PUT").unwrap();
        assert_eq!(put.2, json!({"manual_name": false, "named_turns": 2}));
    }

    #[test]
    fn manual_meta_is_never_named() {
        let (url, log) = meter(Meta { manual_name: true, named_turns: 0, starred: false }, Some("Nope"));
        assert_eq!(auto_name(&url, None, "c1", 1, &msgs(&["hi"]), false).unwrap(), None);
        assert_eq!(suggest(&url, None, "c1", &msgs(&["hi"])).unwrap(), None);
        assert!(!calls(&log).iter().any(|(_, p)| p == "/namer"));
    }

    #[test]
    fn a_name_typed_in_the_app_is_marked_manual_in_meter() {
        let (url, log) = meter(Meta::default(), Some("Nope"));
        assert_eq!(auto_name(&url, None, "c1", 1, &msgs(&["hi"]), true).unwrap(), None);
        let log = log.lock().unwrap();
        assert!(!log.iter().any(|(_, p, _)| p == "/namer"));
        assert_eq!(log.iter().find(|(m, _, _)| m == "PUT").unwrap().2, json!({"manual_name": true, "named_turns": 0}));
    }

    #[test]
    fn namer_refusals_are_errors_and_429_is_told_apart() {
        let (url, _) = mock(|_, path, _| match path {
            "/namer" => (429, r#"{"error":"slow down"}"#.into()),
            _ => (200, serde_json::to_string(&Meta::default()).unwrap()),
        });
        let e = suggest(&url, None, "c1", &msgs(&["hi"])).unwrap_err();
        assert!(kagent::is_rate_limited(&e), "{e:#}");
        let (url, _) = mock(|_, _, _| (404, r#"{"error":"not found"}"#.into()));
        let e = auto_name(&url, None, "c1", 1, &msgs(&["hi"]), false).unwrap_err();
        assert!(!kagent::is_rate_limited(&e) && format!("{e:#}").starts_with("HTTP 404"), "{e:#}");
    }

    #[test]
    fn placeholder_names_detected() {
        let agents = msgs(&["kagent/assistant", "kagent/forge"]);
        for name in ["New conversation", "new", "tester", "Test", "session-3", "Session 1a2b3c4d", "assistant", "forge", "assistant + forge", "kagent/assistant", "  "] {
            assert!(is_placeholder(name, &agents), "{name:?} is a placeholder");
        }
        for name in ["Trip to Lisbon", "botabot", "foo", "assistant + mail", "session-x", "New conversation about taxes"] {
            assert!(!is_placeholder(name, &agents), "{name:?} is someone's name");
        }
        assert!(!is_placeholder("botabot", &[]));
    }

    /// Titles the app makes from agents' human names ("Assistant + Forge", "K8s helper") are
    /// placeholders too, like the raw ones.
    #[test]
    fn human_agent_titles_are_placeholders() {
        let agents = msgs(&["kagent/assistant", "kagent/forge"]);
        assert!(is_placeholder("Assistant + Forge", &agents));
        assert!(is_placeholder("K8s helper", &msgs(&["kagent/k8s-helper"])));
        assert!(is_placeholder("Delegate probe + Assistant", &msgs(&["kagent/delegate-probe", "kagent/assistant"])));
        assert!(!is_placeholder("K8s helper notes", &msgs(&["kagent/k8s-helper"])));
    }

    #[test]
    fn which_conversations_name_these_for_me_takes() {
        let agents = msgs(&["kagent/assistant"]);
        assert!(batch_candidate("New conversation", &agents, false, true, true));
        assert!(batch_candidate("assistant", &agents, false, true, true));
        assert!(!batch_candidate("assistant", &agents, true, true, true), "the person's own name");
        assert!(!batch_candidate("New conversation", &agents, false, false, true), "kagent hasn't got it yet");
        assert!(!batch_candidate("New conversation", &agents, false, true, false), "nothing said yet");
        assert!(!batch_candidate("Trip to Lisbon", &agents, false, true, true), "already named");
    }

    /// Allow on a confirmation sends "Confirmed: go ahead" for the person: the second message
    /// namer sees is the one they typed next, live and after a reload from kagent.
    #[test]
    fn automatic_messages_are_not_the_persons() {
        let t = |s| SystemTime::UNIX_EPOCH + Duration::from_secs(s);
        let live = vec![
            (t(1), "Book my Lisbon trip".to_owned()),
            (t(2), crate::backend::confirm::CONFIRMED.to_owned()),
            (t(3), "Make it the second week of March".to_owned()),
        ];
        let want = msgs(&["Book my Lisbon trip", "Make it the second week of March"]);
        assert_eq!(person_messages(live), want);
        assert_eq!(person_messages(vec![(t(1), "Book my Lisbon trip".into()), (t(2), "Confirmed: go ahead".into())]).len(), 1, "no second turn yet");

        use crate::backend::SessionEvent;
        let replay = vec![
            SessionEvent::At(t(1)),
            SessionEvent::UserPrompt("Book my Lisbon trip".into()),
            SessionEvent::AssistantText("Shall I send it?".into()),
            SessionEvent::At(t(2)),
            SessionEvent::UserPrompt("Confirmed: go ahead".into()),
            SessionEvent::At(t(3)),
            SessionEvent::UserPrompt("Make it the second week of March".into()),
        ];
        let timed = crate::history::timed_entries_from_events(replay, 100)
            .into_iter()
            .filter_map(|(at, e)| if let crate::session::Entry::User(t) = e { Some((at, t)) } else { None })
            .collect();
        assert_eq!(person_messages(timed), want);
    }

    /// A name typed in the form before names were tracked ("botabot") survives the second message.
    #[test]
    fn an_older_typed_name_is_kept() {
        let agents = msgs(&["kagent/assistant", "kagent/k8s-helper"]);
        assert!(!may_auto_name("botabot", &agents, false, false));
        assert!(may_auto_name("botabot", &agents, false, true), "namer's own name is updated at turn 2");
        assert!(may_auto_name("New conversation", &agents, false, false));
        assert!(may_auto_name("assistant + k8s-helper", &agents, false, false));
        assert!(!may_auto_name("New conversation", &agents, true, false));
        assert!(!may_auto_name("Trip", &agents, true, true), "manual wins");
    }

    /// The person renamed it while namer was thinking: no name, and meta isn't overwritten.
    #[test]
    fn a_rename_during_naming_wins() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let gets = Arc::new(AtomicUsize::new(0));
        let g = gets.clone();
        let (url, log) = mock(move |method, path, _| match (method, path) {
            ("GET", _) => {
                let manual = g.fetch_add(1, Ordering::SeqCst) > 0;
                (200, serde_json::to_string(&Meta { manual_name: manual, named_turns: 0, starred: false }).unwrap())
            }
            ("POST", "/namer") => (200, json!({"name": "Trip to Lisbon"}).to_string()),
            _ => (204, String::new()),
        });
        assert_eq!(auto_name(&url, None, "c1", 1, &msgs(&["hi"]), false).unwrap(), None);
        assert!(!calls(&log).iter().any(|(m, _)| m == "PUT"), "manual_name never written back as false");
    }

    #[test]
    fn names_are_cleaned_and_capped() {
        assert_eq!(clean_name(" Lisbon\u{200B} trip\t plans "), Some("Lisbon trip plans".into()));
        assert_eq!(clean_name("\u{202E}\n "), None);
        assert_eq!(clean_name(&"a".repeat(200)).unwrap().chars().count(), MAX_NAME_CHARS);
    }

    #[test]
    fn person_messages_in_order() {
        let t = |s| SystemTime::UNIX_EPOCH + Duration::from_secs(s);
        let got = person_messages(vec![(t(5), "second".into()), (t(1), " first ".into()), (t(3), "  ".into())]);
        assert_eq!(got, msgs(&["first", "second"]));
    }

    /// Against the lab: names one of your assistant conversations without renaming anything.
    /// `BOTABOT_LIVE_KAGENT=https://botabot.snowy-geological.ts.net cargo test --features runtime-shaders -- --ignored live_namer --nocapture`
    #[test]
    #[ignore]
    fn live_namer() {
        let url = std::env::var("BOTABOT_LIVE_KAGENT").expect("set BOTABOT_LIVE_KAGENT");
        let agent = std::env::var("BOTABOT_LIVE_AGENT").unwrap_or_else(|_| "kagent/assistant".into());
        let token = kagent::bearer(&agent).unwrap();
        let session = kagent::list_sessions(&url, &agent).unwrap().into_iter().next().expect("a session");
        let meta = kagent::meta(&url, token.as_deref(), &session.id).unwrap();
        let started = std::time::Instant::now();
        let name = kagent::name_conversation(
            &url,
            token.as_deref(),
            &session.id,
            &msgs(&["Can you help me plan a weekend trip to Lisbon in March?", "Mostly food and museums."]),
        )
        .unwrap();
        println!("context {} meta {meta:?} name {name:?} in {:?}", session.id, started.elapsed());
        assert!(name.is_some_and(|n| clean_name(&n).is_some()));
        let e = kagent::name_conversation(&url, token.as_deref(), "00000000-0000-0000-0000-000000000000", &msgs(&["hi"])).unwrap_err();
        assert!(format!("{e:#}").starts_with("HTTP 404"), "{e:#}");
    }
}
