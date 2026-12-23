//! Mail answers shown to the person, not given to the assistant's model (ms-broker's
//! `/link/shown`, through the kagent gateway, with the person's own sign-in as
//! [`super::confirm`] does). When the pinned assistant asks the mail agent something while its
//! own session hasn't read mail, the answer is kept by the broker as a **shown block** and drawn by
//! the app in that conversation; the model only hears that an answer was shown. **Use this** puts
//! the text into the session (the broker marks the session as having read mail first).

use anyhow::{Context, anyhow};
use serde_json::Value;

use super::kagent::{agent, base_url, bearer, explain_status, is_context_id, with_auth};

/// One answer drawn in a conversation. `text` came from an agent that read the person's mail:
/// shown as plain text only.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShownBlock {
    pub id: String,
    /// The conversation (kagent session) it was shown in.
    pub session: String,
    /// The agent that answered, e.g. "kagent/mail".
    pub agent: String,
    pub text: String,
    /// RFC 3339, as the broker recorded it.
    pub created: String,
}

/// The broker's list for `session`: blocks with no id are dropped.
pub fn parse_blocks(session: &str, v: &Value) -> Vec<ShownBlock> {
    let Some(list) = v.as_array() else { return Vec::new() };
    list.iter()
        .filter_map(|b| {
            let s = |k: &str| b.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
            let id = s("id");
            (!id.is_empty()).then(|| ShownBlock { id, session: session.to_owned(), agent: s("agent"), text: s("text"), created: s("created") })
        })
        .collect()
}

/// The broker's answer to Use this: the block's text, once the session is marked.
pub fn parse_used(status: u16, body: &str) -> anyhow::Result<String> {
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    match (status, v.get("text").and_then(Value::as_str), v.get("error").and_then(Value::as_str)) {
        (200..=299, Some(t), _) => Ok(t.to_owned()),
        (200..=299, None, _) => Err(anyhow!("the broker's answer had no text")),
        (_, _, Some(m)) => Err(anyhow!("{m}")),
        _ => Err(explain_status(ureq::http::StatusCode::from_u16(status).unwrap_or(ureq::http::StatusCode::BAD_GATEWAY), body)),
    }
}

fn token() -> anyhow::Result<String> {
    bearer("")?.ok_or_else(|| anyhow!("sign in to Botabot first"))
}

/// The answers shown in conversation `session`, oldest first.
pub fn list(kagent_url: &str, session: &str) -> anyhow::Result<Vec<ShownBlock>> {
    if !is_context_id(session) {
        return Ok(Vec::new());
    }
    let url = format!("{}/link/shown?session={session}", base_url(kagent_url));
    let resp = with_auth(agent().get(&url), Some(&token()?)).call().with_context(|| format!("GET {url}"))?;
    let status = resp.status();
    let text = resp.into_body().read_to_string().unwrap_or_default();
    if !status.is_success() {
        return Err(explain_status(status, &text));
    }
    Ok(parse_blocks(session, &serde_json::from_str(&text).unwrap_or(Value::Null)))
}

/// Use this: the broker marks the block's session as having read mail, then gives its text.
pub fn use_block(kagent_url: &str, id: &str) -> anyhow::Result<String> {
    let url = format!("{}/link/shown/{}/use", base_url(kagent_url), super::embers::segment(id));
    let resp = with_auth(agent().post(&url), Some(&token()?)).send_json(serde_json::json!({})).with_context(|| format!("POST {url}"))?;
    let status = resp.status().as_u16();
    parse_used(status, &resp.into_body().read_to_string().unwrap_or_default())
}

/// A made-up answer for `BOTABOT_EMBERS_DEMO=1`, shown in conversation `session`.
pub fn demo_block(session: &str, created: &str) -> ShownBlock {
    ShownBlock {
        id: "demo-shown".into(),
        session: session.into(),
        agent: "kagent/mail".into(),
        text: "Two mails from Dana Whitfield today:\n- 09:12 \"Q1 plan\": asks to meet next Tuesday.\n- 11:40 \"Re: budget\": the spreadsheet is attached.".into(),
        created: created.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn blocks_are_read_for_their_session() {
        let v = json!([
            {"id": "a1", "agent": "kagent/mail", "text": "Two mails today", "created": "2026-12-23T09:00:00Z"},
            {"agent": "kagent/mail", "text": "no id"}
        ]);
        let got = parse_blocks("ctx-1", &v);
        assert_eq!(
            got,
            vec![ShownBlock {
                id: "a1".into(),
                session: "ctx-1".into(),
                agent: "kagent/mail".into(),
                text: "Two mails today".into(),
                created: "2026-12-23T09:00:00Z".into()
            }]
        );
        assert!(parse_blocks("ctx-1", &json!({"error": "x"})).is_empty());
    }

    #[test]
    fn use_gives_the_text_or_says_why_not() {
        assert_eq!(parse_used(200, r#"{"text":"Two mails today"}"#).unwrap(), "Two mails today");
        assert!(parse_used(200, "{}").is_err());
        let e = parse_used(502, r#"{"error":"couldn't record that this conversation has read your mail"}"#).unwrap_err();
        assert!(format!("{e:#}").contains("couldn't record"), "{e:#}");
        assert!(parse_used(404, r#"{"error":"no such answer"}"#).is_err());
    }
}
