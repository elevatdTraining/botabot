//! Connecting a person's Microsoft 365 mailbox to the lab's ms-broker, so the `mail` agent can
//! read their mail, read-only, without ever holding a credential.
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
    let url = format!("{}/mail/{path}", base_url(kagent_url));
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
            return Err(anyhow!("this kagent has no mail connection (ms-broker isn't set up)"));
        }
        return Err(explain_status(status, &text));
    }
    Ok(value)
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
    authorize_url(&call(kagent_url, "POST", "link")?)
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

/// Whether a session's agent is one that reads mail (and so needs a connected mailbox).
pub fn is_mail_agent(agent: &str) -> bool {
    agent.rsplit('/').next() == Some("mail")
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
    fn only_microsoft_sign_in_pages_are_opened() {
        let ok = json!({"url": "https://login.microsoftonline.com/t/oauth2/v2.0/authorize?client_id=x"});
        assert!(authorize_url(&ok).is_ok());
        for bad in [json!({"url": "https://evil.example/login.microsoftonline.com/"}), json!({"url": "http://login.microsoftonline.com/x"}), json!({})] {
            assert!(authorize_url(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn mail_agents() {
        assert!(is_mail_agent("kagent/mail"));
        assert!(is_mail_agent("mail"));
        assert!(!is_mail_agent("kagent/mail-probe"));
        assert!(!is_mail_agent("kagent/assistant"));
    }
}
