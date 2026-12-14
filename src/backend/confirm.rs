//! Confirmations the lab's ms-broker asks of you: once an agent has read untrusted content (your
//! mail, say), an outbound step it then wants to take (a push, a pull request) waits for you to
//! say yes. The app polls the pending list and shows each in its conversation, with Allow and Deny.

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
    /// The card's text.
    pub fn prompt(&self) -> String {
        format!("The assistant wants to {}: {}", self.tool, self.summary)
    }
}

/// The message sent to the session after Allow, so the agent goes on.
pub const CONFIRMED: &str = "Confirmed: go ahead";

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

    #[test]
    fn prompt_copy() {
        let p = Pending { id: "c1".into(), session: "s".into(), tool: "push".into(), summary: "main to origin".into(), created_at: String::new() };
        assert_eq!(p.prompt(), "The assistant wants to push: main to origin");
    }
}
