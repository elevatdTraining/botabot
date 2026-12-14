//! Connecting a person's Microsoft 365 account to the lab's ms-broker, so Botabot's agents (the
//! `mail` agent, and the assistant through it) can read their mail, read-only, without ever
//! holding a credential.
//!
//! Connecting is Microsoft's own sign-in in the browser: Botabot asks the broker to start a link,
//! opens the authorize page it returns, and Entra sends the browser back to the broker, which
//! redeems the code itself (so the refresh token goes from Entra straight to the broker). Every
//! call carries the person's Entra sign-in, through the same gateway as kagent.

use anyhow::{Context, anyhow};
use serde_json::{Value, json};

use super::kagent::{agent, base_url, bearer, explain_status, with_auth};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    pub linked: bool,
    /// The mailbox's account, e.g. sam@insightfullens.com.
    pub upn: Option<String>,
    /// When it was linked (RFC 3339). Changes on every new link, so a re-link can be noticed.
    pub linked_at: Option<String>,
}

fn call(kagent_url: &str, method: &str, path: &str) -> anyhow::Result<Value> {
    let url = endpoint(kagent_url, path);
    let token = bearer("")?.ok_or_else(|| anyhow!("sign in to Botabot first"))?;
    let resp = match method {
        "GET" => with_auth(agent().get(&url), Some(&token)).call(),
        _ => with_auth(agent().post(&url), Some(&token)).send_json(json!({})),
    }
    .with_context(|| format!("{method} {url}"))?;
    let status = resp.status();
    let text = resp.into_body().read_to_string().unwrap_or_default();
    let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if !status.is_success() {
        if let Some(e) = value.get("error").and_then(Value::as_str) {
            return Err(anyhow!("{e}"));
        }
        if status.as_u16() == 404 {
            return Err(anyhow!("this kagent has no Microsoft 365 connection (ms-broker isn't set up)"));
        }
        return Err(explain_status(status, &text));
    }
    Ok(value)
}

/// The broker's link routes: `/link/m365` to start, `/link/m365/<path>` for the rest.
pub fn endpoint(kagent_url: &str, path: &str) -> String {
    let base = format!("{}/link/m365", base_url(kagent_url));
    if path.is_empty() { base } else { format!("{base}/{path}") }
}

pub fn parse_status(v: &Value) -> Status {
    let s = |k: &str| v.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    Status { linked: v.get("linked").and_then(Value::as_bool).unwrap_or(false), upn: s("upn"), linked_at: s("linked_at") }
}

/// Whether your mailbox is connected, and as whom.
pub fn status(kagent_url: &str) -> anyhow::Result<Status> {
    call(kagent_url, "GET", "status").map(|v| parse_status(&v))
}

/// Starts Microsoft's sign-in: returns the authorize page to open in the browser.
pub fn start(kagent_url: &str) -> anyhow::Result<String> {
    authorize_url(&call(kagent_url, "POST", "")?)
}

pub fn authorize_url(v: &Value) -> anyhow::Result<String> {
    match v.get("url").and_then(Value::as_str) {
        Some(u) if u.starts_with("https://login.microsoftonline.com/") => Ok(u.to_owned()),
        _ => Err(anyhow!("the broker didn't return a Microsoft sign-in page")),
    }
}

/// Disconnects: the broker forgets your refresh token.
pub fn unlink(kagent_url: &str) -> anyhow::Result<()> {
    call(kagent_url, "POST", "unlink").map(|_| ())
}

/// Whether a session's agent reaches Microsoft 365: the mail agent itself, and the assistant,
/// which asks the mail agent.
pub fn uses_m365(agent: &str) -> bool {
    matches!(agent.rsplit('/').next(), Some("mail" | "assistant"))
}

/// Whether an agent's reply passes on the broker's "not connected" refusal (today's wording, and
/// the one from before Microsoft 365 replaced mail).
pub fn is_unlinked_message(text: &str) -> bool {
    text.contains("hasn't connected Microsoft 365") || text.contains("hasn't linked mail")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_parses_linked_and_unlinked() {
        let s = parse_status(&json!({"linked": true, "upn": "sam@insightfullens.com", "linked_at": "2026-12-14T20:00:00Z"}));
        assert!(s.linked);
        assert_eq!(s.upn.as_deref(), Some("sam@insightfullens.com"));
        assert_eq!(s.linked_at.as_deref(), Some("2026-12-14T20:00:00Z"));
        assert_eq!(parse_status(&json!({"linked": false})), Status::default());
        assert_eq!(parse_status(&Value::Null), Status::default());
    }

    #[test]
    fn endpoints_are_the_link_m365_routes() {
        assert_eq!(endpoint("https://kagent.example/", ""), "https://kagent.example/link/m365");
        assert_eq!(endpoint("https://kagent.example", "status"), "https://kagent.example/link/m365/status");
        assert_eq!(endpoint("https://kagent.example", "unlink"), "https://kagent.example/link/m365/unlink");
    }

    #[test]
    fn only_microsoft_sign_in_pages_are_opened() {
        let ok = json!({"url": "https://login.microsoftonline.com/t/oauth2/v2.0/authorize?client_id=x"});
        assert!(authorize_url(&ok).is_ok());
        for bad in [json!({"url": "https://evil.example/login.microsoftonline.com/"}), json!({"url": "http://login.microsoftonline.com/x"}), json!({})] {
            assert!(authorize_url(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn agents_that_reach_microsoft_365() {
        assert!(uses_m365("kagent/mail"));
        assert!(uses_m365("mail"));
        assert!(uses_m365("kagent/assistant"));
        assert!(!uses_m365("kagent/mail-probe"));
        assert!(!uses_m365("kagent/coder"));
    }

    #[test]
    fn the_brokers_unlinked_message_is_recognized() {
        assert!(is_unlinked_message(
            "Sorry: the person hasn't connected Microsoft 365 yet: ask them to choose Connect Microsoft 365 in Botabot"
        ));
        assert!(is_unlinked_message("the person hasn't linked mail yet: ask them to choose Connect mail in Botabot"));
        assert!(!is_unlinked_message("Dana sent you the quarterly numbers."));
    }
}
