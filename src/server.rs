//! Client for a Botabot server: discovery (`/.well-known/botabot`) and `/me`.
//!
//! The app is configured with nothing but the server's URL. Discovery says which tenant,
//! public client and scope to sign in with; the sign-in itself is `auth`'s PKCE flow.

use anyhow::{Context as _, bail};
use serde::Deserialize;

use crate::auth::AuthConfig;

/// What the server says about how to sign in to it.
#[derive(Clone, Debug, Deserialize)]
pub struct Discovery {
    pub tenant_id: String,
    pub client_id: String,
    pub scope: String,
    #[serde(default)]
    pub authority_host: Option<String>,
}

impl Discovery {
    pub fn auth_config(&self) -> AuthConfig {
        AuthConfig {
            tenant_id: self.tenant_id.clone(),
            client_id: self.client_id.clone(),
            agent_scopes: Default::default(),
            default_scope: Some(self.scope.clone()),
            authority_host: self.authority_host.clone(),
            approval_scope: None,
        }
    }
}

/// Who the server says you are.
#[derive(Clone, Debug, Deserialize)]
pub struct Me {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub roles: Vec<String>,
}

/// `https://host/` or `host:port` → `https://host` / `http://host:port` for localhost.
pub fn normalize_url(url: &str) -> String {
    let url = url.trim().trim_end_matches('/');
    if url.contains("://") {
        url.to_owned()
    } else if url.starts_with("localhost") || url.starts_with("127.") {
        format!("http://{url}")
    } else {
        format!("https://{url}")
    }
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(std::time::Duration::from_secs(15)))
        .build()
        .into()
}

fn error_of(status: u16, body: &serde_json::Value) -> String {
    body.get("error")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("HTTP {status}"))
}

/// Blocking; call off the UI thread.
pub fn discover(base: &str) -> anyhow::Result<Discovery> {
    let url = format!("{base}/.well-known/botabot");
    let mut resp = agent().get(&url).call().with_context(|| format!("contacting {base}"))?;
    let status = resp.status().as_u16();
    let body: serde_json::Value = resp.body_mut().read_json().unwrap_or_default();
    if status != 200 {
        bail!("{url}: {}", error_of(status, &body));
    }
    serde_json::from_value(body).with_context(|| format!("{url} isn't a Botabot server"))
}

/// Blocking; call off the UI thread.
pub fn me(base: &str, token: &str) -> anyhow::Result<Me> {
    let mut resp = agent()
        .get(format!("{base}/me"))
        .header("Authorization", format!("Bearer {token}"))
        .call()
        .with_context(|| format!("contacting {base}"))?;
    let status = resp.status().as_u16();
    let body: serde_json::Value = resp.body_mut().read_json().unwrap_or_default();
    match status {
        200 => Ok(serde_json::from_value(body)?),
        401 => bail!("the server didn't accept your sign-in: {}", error_of(status, &body)),
        403 => bail!("signed in, but not allowed: {}", error_of(status, &body)),
        _ => bail!("{}", error_of(status, &body)),
    }
}

/// Discovery, then a token for the server's scope (refreshing as needed), then `/me`.
/// Blocking; needs an earlier interactive sign-in with the same tenant and client.
pub fn check(base: &str) -> anyhow::Result<Me> {
    let d = discover(base)?;
    let token = crate::auth::access_token(&d.auth_config(), &d.scope)?;
    me(base, &token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_get_a_scheme() {
        assert_eq!(normalize_url("botabot.example.org/"), "https://botabot.example.org");
        assert_eq!(normalize_url("localhost:8787"), "http://localhost:8787");
        assert_eq!(normalize_url(" http://127.0.0.1:8787/ "), "http://127.0.0.1:8787");
    }
}
