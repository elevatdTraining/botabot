//! An ember's cards for its sponsor, from the lab's ms-broker (`/link/ember/cards`) through the
//! kagent gateway, with the person's own sign-in (as [`super::confirm`] does). An ember (Navi, the
//! first) places tentative holds and prepares replies; each card waits for the sponsor to approve
//! (as shown, or edited first) or decline it.
//!
//! Approve names the draft the person saw (`seen`, its `draft_hash` as listed): if the ember
//! rewrote it since, the broker refuses (409) and the page shows the new one.

use anyhow::{Context, anyhow};
use serde_json::{Value, json};

use super::kagent::{agent, base_url, bearer, explain_status, with_auth};

/// Where the request came from, and where the reply goes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Channel {
    #[default]
    Mail,
    Chat,
}

/// The tentative hold the ember placed on the sponsor's calendar (RFC 3339, UTC).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Hold {
    pub start: String,
    pub end: String,
}

/// One open card. Every text field comes, in the end, from an agent that read untrusted mail or
/// chat: shown as plain text only.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EmberCard {
    pub id: String,
    /// The ember's name, e.g. "navi".
    pub ember: String,
    pub summary: String,
    pub channel: Channel,
    /// The reply as prepared. None: none recorded (a mail draft to open and edit first).
    pub draft_text: Option<String>,
    /// Lowercase sha256 hex of the draft as listed: sent back as `seen` on approve.
    pub draft_hash: String,
    pub hold: Option<Hold>,
    pub state: String,
    /// When the ember made it (RFC 3339), if the broker says.
    pub created: Option<String>,
}

/// What the broker said to an approve or a decline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reply {
    Done,
    /// The ember rewrote the draft since the list was read: nothing was sent.
    DraftChanged,
    /// Not done, and why (already settled, nothing to send yet, recipients changed, …).
    Refused(String),
    /// No approval token could be had, or the broker refused it: nothing was sent. Offer Sign in.
    SignIn(String),
    /// The broker stopped mid-send: the reply may have gone. The card is Sending now (Dismiss).
    MaybeSent,
}

/// The broker's wording for a draft rewritten since it was listed.
pub const DRAFT_CHANGED: &str = "the draft changed since you looked";
/// The broker's wording for an approve with no valid approval token (401).
pub const APPROVAL_SIGN_IN: &str = "sign in to Botabot again to approve this";
/// The header approve sends the approval token in (ms-broker's `APPROVAL_HEADER`).
pub const APPROVAL_HEADER: &str = "x-botabot-approval-token";
/// The broker's wording for a send that may have gone (the card stays Sending).
pub const MAYBE_SENT: &str = "this may have been sent — check your Sent Items";

/// A card the broker stopped sending mid-way (`state` "sending"): it can only be dismissed.
pub fn is_sending(card: &EmberCard) -> bool {
    card.state == "sending"
}

pub fn parse_cards(v: &Value) -> Vec<EmberCard> {
    let Some(list) = v.as_array() else { return Vec::new() };
    list.iter()
        .filter_map(|c| {
            let s = |k: &str| c.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
            let id = s("id");
            let hold = c.get("hold").filter(|h| h.is_object()).map(|h| {
                let t = |k: &str| h.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
                Hold { start: t("start"), end: t("end") }
            });
            (!id.is_empty()).then(|| EmberCard {
                id,
                ember: s("ember"),
                summary: s("summary"),
                channel: if s("channel") == "chat" { Channel::Chat } else { Channel::Mail },
                draft_text: c.get("draft_text").and_then(Value::as_str).map(str::to_owned),
                draft_hash: s("draft_hash"),
                hold,
                state: s("state"),
                created: c.get("created").and_then(Value::as_str).map(str::to_owned),
            })
        })
        .collect()
}

/// Approve's body: the draft as seen, and the edited text when there is one.
pub fn approve_body(seen: &str, text: Option<&str>) -> Value {
    match text {
        Some(t) => json!({"seen": seen, "text": t}),
        None => json!({"seen": seen}),
    }
}

/// The broker's answer to an approve or a decline. A 5xx (or anything unexpected) is an error.
pub fn parse_reply(status: u16, body: &str) -> anyhow::Result<Reply> {
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let msg = v.get("error").and_then(Value::as_str).map(str::to_owned);
    match (status, msg) {
        (200..=299, _) => Ok(Reply::Done),
        (401, Some(m)) if m == APPROVAL_SIGN_IN => Ok(Reply::SignIn(m)),
        (409, Some(m)) if m == DRAFT_CHANGED => Ok(Reply::DraftChanged),
        (409 | 502, Some(m)) if m == MAYBE_SENT => Ok(Reply::MaybeSent),
        // The broker's own 403s (JSON; the gateway's are plain text): not the person's approval
        // token, or Botabot approvals refused.
        (403 | 404 | 409, Some(m)) => Ok(Reply::Refused(m)),
        (_, Some(m)) if status >= 500 => Err(anyhow!("{m}")),
        _ => Err(explain_status(ureq::http::StatusCode::from_u16(status).unwrap_or(ureq::http::StatusCode::BAD_GATEWAY), body)),
    }
}

fn token() -> anyhow::Result<String> {
    bearer("")?.ok_or_else(|| anyhow!("sign in to Botabot first"))
}

/// Your embers' open cards.
pub fn cards(kagent_url: &str) -> anyhow::Result<Vec<EmberCard>> {
    let url = format!("{}/link/ember/cards", base_url(kagent_url));
    let resp = with_auth(agent().get(&url), Some(&token()?)).call().with_context(|| format!("GET {url}"))?;
    let status = resp.status();
    let text = resp.into_body().read_to_string().unwrap_or_default();
    if !status.is_success() {
        return Err(explain_status(status, &text));
    }
    Ok(parse_cards(&serde_json::from_str(&text).unwrap_or(Value::Null)))
}

/// The broker's `/link/ember/mine`: the person's ember's name, None when they have none.
pub fn parse_mine(v: &Value) -> Option<String> {
    v.get("name").and_then(Value::as_str).map(str::trim).filter(|n| !n.is_empty()).map(str::to_owned)
}

/// Your ember's name (`GET /link/ember/mine`), None when you have none.
pub fn mine(kagent_url: &str) -> anyhow::Result<Option<String>> {
    let url = format!("{}/link/ember/mine", base_url(kagent_url));
    let resp = with_auth(agent().get(&url), Some(&token()?)).call().with_context(|| format!("GET {url}"))?;
    let status = resp.status();
    let text = resp.into_body().read_to_string().unwrap_or_default();
    if !status.is_success() {
        return Err(explain_status(status, &text));
    }
    Ok(parse_mine(&serde_json::from_str(&text).unwrap_or(Value::Null)))
}

/// Approves card `id`: sends its draft as `seen` (its `draft_hash`), or `text` instead. With the
/// bearer goes the approval token: a token for the blueprint (`approval_scope` in auth.json),
/// acquired silently for this click and never cached; the broker sends the reply with it alone.
/// When none can be had (signed out, or Entra wants the person to sign in again): `SignIn`.
pub fn approve(kagent_url: &str, id: &str, seen: &str, text: Option<&str>) -> anyhow::Result<Reply> {
    let bearer = token()?;
    let approval = match approval_token() {
        Ok(t) => t,
        Err(e) => {
            log::info!("embers: no approval token: {e:#}");
            return Ok(Reply::SignIn(format!("{e:#}")));
        }
    };
    post_as(kagent_url, id, "approve", approve_body(seen, text), &bearer, Some(&approval))
}

fn approval_token() -> anyhow::Result<String> {
    let cfg = crate::auth::config().ok_or_else(|| anyhow!("sign in to Botabot first"))?;
    let scope = cfg
        .approval_scope
        .clone()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow!("auth.json has no approval_scope: copy the lab's new botabot-auth.json (lab/tofu) and sign in again"))?;
    crate::auth::fresh_access_token(&cfg, &scope)
}

/// Declines card `id`: the broker removes the hold and the draft.
pub fn decline(kagent_url: &str, id: &str) -> anyhow::Result<Reply> {
    post(kagent_url, id, "decline", json!({}))
}

/// Dismisses Sending card `id` (the reply may have gone; the hold stays).
pub fn dismiss(kagent_url: &str, id: &str) -> anyhow::Result<Reply> {
    post(kagent_url, id, "dismiss", json!({}))
}

fn post(kagent_url: &str, id: &str, what: &str, body: Value) -> anyhow::Result<Reply> {
    post_as(kagent_url, id, what, body, &token()?, None)
}

fn post_as(kagent_url: &str, id: &str, what: &str, body: Value, bearer: &str, approval: Option<&str>) -> anyhow::Result<Reply> {
    let url = format!("{}/link/ember/cards/{}/{what}", base_url(kagent_url), segment(id));
    let mut req = with_auth(agent().post(&url), Some(bearer));
    if let Some(a) = approval {
        req = req.header(APPROVAL_HEADER, a);
    }
    let resp = req.send_json(body).with_context(|| format!("POST {url}"))?;
    let status = resp.status().as_u16();
    parse_reply(status, &resp.into_body().read_to_string().unwrap_or_default())
}

/// A card id as one path segment: anything but letters, digits, `-` and `_` is percent-encoded.
pub(crate) fn segment(id: &str) -> String {
    let mut out = String::with_capacity(id.len());
    for b in id.bytes() {
        if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// "Tue 10:00–10:30" in `tz` (the day again when the hold ends on another one). None: a time the
/// broker sent that can't be read.
pub fn hold_label(hold: &Hold, tz: &jiff::tz::TimeZone) -> Option<String> {
    let at = |t: &str| t.trim().parse::<jiff::Timestamp>().ok().map(|ts| ts.to_zoned_datetime(tz.clone()));
    let (start, end) = (at(&hold.start)?, at(&hold.end)?);
    let tail = if start.date() == end.date() { end.strftime("%H:%M").to_string() } else { end.strftime("%a %H:%M").to_string() };
    Some(format!("{}–{tail}", start.strftime("%a %H:%M")))
}

/// Lowercase sha256 hex of a draft as shown (of `""` when there is none), as the broker lists it.
pub fn draft_hash(text: Option<&str>) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(text.unwrap_or("").as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// Two made-up cards for `BOTABOT_EMBERS_DEMO=1`: a mail with a hold whose draft must be opened
/// and edited first (open), and a chat reply the broker stopped sending mid-way (sending).
pub fn demo_cards() -> Vec<EmberCard> {
    let chat = "Friday works for me. Shall we say 2pm, in the usual room?\n\nSam";
    vec![
        EmberCard {
            id: "demo-mail".into(),
            ember: "navi".into(),
            summary: "Dana Whitfield asks to meet next Tuesday about the Q1 plan".into(),
            channel: Channel::Mail,
            draft_text: None,
            draft_hash: draft_hash(None),
            hold: Some(Hold { start: "2026-12-29T16:00:00Z".into(), end: "2026-12-29T16:30:00Z".into() }),
            state: "open".into(),
            created: None,
        },
        EmberCard {
            id: "demo-chat".into(),
            ember: "navi".into(),
            summary: "Lee Park asks in Teams whether Friday afternoon works".into(),
            channel: Channel::Chat,
            draft_text: Some(chat.into()),
            draft_hash: draft_hash(Some(chat)),
            hold: None,
            state: "sending".into(),
            created: None,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"[
      {"id": "card-1", "ember": "navi", "summary": "Dana asks to meet Tuesday about the Q1 plan", "channel": "mail",
       "draft_text": null, "draft_hash": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
       "hold": {"start": "2026-12-29T16:00:00Z", "end": "2026-12-29T16:30:00Z"}, "state": "open",
       "created": "2026-12-23T07:00:00Z"},
      {"id": "card-2", "ember": "navi", "summary": "Lee asks if Friday works", "channel": "chat",
       "draft_text": "Friday works. 2pm?", "draft_hash": "ab12", "hold": null, "state": "open", "extra": 1},
      {"ember": "navi", "summary": "no id"}
    ]"#;

    #[test]
    fn parse_cards_reads_the_list() {
        let got = parse_cards(&serde_json::from_str(SAMPLE).unwrap());
        assert_eq!(got.len(), 2, "the card with no id is dropped");
        assert_eq!(
            got[0],
            EmberCard {
                id: "card-1".into(),
                ember: "navi".into(),
                summary: "Dana asks to meet Tuesday about the Q1 plan".into(),
                channel: Channel::Mail,
                draft_text: None,
                draft_hash: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into(),
                hold: Some(Hold { start: "2026-12-29T16:00:00Z".into(), end: "2026-12-29T16:30:00Z".into() }),
                state: "open".into(),
                created: Some("2026-12-23T07:00:00Z".into()),
            }
        );
        assert_eq!(got[1].created, None);
        assert_eq!(got[1].channel, Channel::Chat);
        assert_eq!(got[1].draft_text.as_deref(), Some("Friday works. 2pm?"));
        assert_eq!(got[1].hold, None);
        assert!(parse_cards(&serde_json::json!({"error": "nope"})).is_empty());
        assert!(parse_cards(&Value::Null).is_empty());
    }

    #[test]
    fn mine_is_the_ember_or_none() {
        assert_eq!(parse_mine(&json!({"name": "navi"})).as_deref(), Some("navi"));
        assert_eq!(parse_mine(&json!({"name": null})), None);
        assert_eq!(parse_mine(&json!({"name": " "})), None);
        assert_eq!(parse_mine(&Value::Null), None);
    }

    #[test]
    fn approve_body_carries_edited_text() {
        assert_eq!(approve_body("ab12", Some("Friday at 3 instead?")), json!({"seen": "ab12", "text": "Friday at 3 instead?"}));
        // Approved as shown: only what was seen, no text.
        assert_eq!(approve_body("ab12", None), json!({"seen": "ab12"}));
    }

    #[test]
    fn replies_map_to_what_the_page_does() {
        assert_eq!(parse_reply(200, r#"{"state":"approved"}"#).unwrap(), Reply::Done);
        assert_eq!(parse_reply(409, r#"{"error":"the draft changed since you looked"}"#).unwrap(), Reply::DraftChanged);
        assert_eq!(
            parse_reply(409, r#"{"error":"the draft's recipients changed"}"#).unwrap(),
            Reply::Refused("the draft's recipients changed".into())
        );
        assert_eq!(parse_reply(404, r#"{"error":"no such card"}"#).unwrap(), Reply::Refused("no such card".into()));
        // The broker's own 403s (another person's approval token, Botabot approvals refused) are
        // shown as said; the gateway's (no Botabot role) is an error.
        let refused = "Microsoft 365 wouldn't let Botabot approvals send this as you: sign in to Botabot again and retry";
        assert_eq!(parse_reply(403, &json!({"error": refused}).to_string()).unwrap(), Reply::Refused(refused.into()));
        assert!(parse_reply(403, "RBAC: access denied").is_err());
        assert_eq!(parse_reply(409, &json!({"error": MAYBE_SENT}).to_string()).unwrap(), Reply::MaybeSent);
        assert_eq!(parse_reply(502, &json!({"error": MAYBE_SENT}).to_string()).unwrap(), Reply::MaybeSent);
        let e = parse_reply(502, r#"{"error":"couldn't send: try again shortly"}"#).unwrap_err();
        assert!(format!("{e:#}").contains("couldn't send"), "{e:#}");
    }

    #[test]
    fn approval_sign_in_asks_to_sign_in_again() {
        let r = parse_reply(401, &json!({"error": APPROVAL_SIGN_IN}).to_string()).unwrap();
        assert_eq!(r, Reply::SignIn(APPROVAL_SIGN_IN.into()));
        // The gateway's own 401 is still an error.
        assert!(parse_reply(401, "Jwt is missing").is_err());
    }

    /// Approve sends the approval token in its own header beside the bearer; decline doesn't.
    #[test]
    fn approve_sends_the_approval_token() {
        use std::io::{Read, Write};
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}", server.local_addr().unwrap().port());
        let seen = std::thread::spawn(move || {
            let mut heads = Vec::new();
            for _ in 0..2 {
                let (mut s, _) = server.accept().unwrap();
                let mut data = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    let n = s.read(&mut buf).unwrap();
                    data.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&data).to_string();
                    if let Some((head, body)) = text.split_once("\r\n\r\n") {
                        let len = head
                            .lines()
                            .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap()))
                            .unwrap_or(0);
                        if body.len() >= len || n == 0 {
                            heads.push(head.to_ascii_lowercase());
                            break;
                        }
                    }
                }
                let body = r#"{"state":"approved"}"#;
                write!(s, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
            }
            heads
        });
        let body = approve_body("ab12", None);
        assert_eq!(post_as(&url, "card-1", "approve", body, "bearer-1", Some("approval-1")).unwrap(), Reply::Done);
        assert_eq!(post_as(&url, "card-1", "decline", json!({}), "bearer-1", None).unwrap(), Reply::Done);
        let heads = seen.join().unwrap();
        assert!(heads[0].starts_with("post /link/ember/cards/card-1/approve"), "{}", heads[0]);
        assert!(heads[0].contains("authorization: bearer bearer-1"), "{}", heads[0]);
        assert!(heads[0].contains(&format!("{APPROVAL_HEADER}: approval-1")), "{}", heads[0]);
        assert!(!heads[1].contains(APPROVAL_HEADER), "{}", heads[1]);
    }

    #[test]
    fn hold_shows_in_local_time() {
        let hold = Hold { start: "2026-12-29T16:00:00Z".into(), end: "2026-12-29T16:30:00Z".into() };
        let chicago = jiff::tz::TimeZone::get("America/Chicago").unwrap();
        assert_eq!(hold_label(&hold, &chicago).as_deref(), Some("Tue 10:00–10:30"));
        assert_eq!(hold_label(&hold, &jiff::tz::TimeZone::UTC).as_deref(), Some("Tue 16:00–16:30"));
        let late = Hold { start: "2026-12-29T23:30:00Z".into(), end: "2026-12-30T00:30:00Z".into() };
        assert_eq!(hold_label(&late, &jiff::tz::TimeZone::UTC).as_deref(), Some("Tue 23:30–Wed 00:30"));
        assert_eq!(hold_label(&Hold { start: "soon".into(), end: "".into() }, &chicago), None);
    }

    #[test]
    fn demo_has_an_open_mail_with_a_hold_and_a_sending_chat() {
        let d = demo_cards();
        assert_eq!(d.len(), 2);
        assert!(d[0].channel == Channel::Mail && d[0].hold.is_some() && d[0].draft_text.is_none());
        assert!(!is_sending(&d[0]));
        assert!(d[1].channel == Channel::Chat && d[1].draft_text.is_some() && is_sending(&d[1]));
        // The broker's hash of "" (a mail draft with no text).
        assert_eq!(d[0].draft_hash, "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    }

    #[test]
    fn card_ids_stay_one_path_segment() {
        assert_eq!(segment("card-1_a"), "card-1_a");
        assert_eq!(segment("../x?y"), "%2E%2E%2Fx%3Fy");
    }
}
