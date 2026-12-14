//! ms-broker: links each person's Microsoft mailbox once, and answers the `mail` gateway's
//! ext_authz with that person's token for the mail app.
//!
//! - **Linking** (`:8080`, through the Entra-checked `kagent` gateway): auth code + PKCE against
//!   the `botabot-lab-mail` app, run by the broker itself, so the refresh token goes from Entra
//!   straight here. The account that signs in must be the account that started the link.
//! - **Each tool call** (`:8081`, ext_authz, reached only by the `mail` gateway): the session's
//!   actor token -> kagent -> the person who created the session -> their refresh token -> an
//!   access token for the mail app, handed back in `x-user-assertion` for the gateway's OBO.
//! - **Taint and confirmations** (D1, [`taint`]): `:8083` for `delegate-mcp` and `git-broker`,
//!   `:8084` for the tools gateway's ext_authz, and the person's confirmations on `:8080`.
//!
//! The rules it keeps (from git-broker): reachable only through a gateway; never acts as itself;
//! unlinked people get nothing; one audit line per decision, never a token.

pub mod agentid;
pub mod authz;
pub mod entra;
pub mod identity;
pub mod link;
pub mod store;
pub mod taint;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use connector_core::Secret;
use serde::Deserialize;

pub use agentid::{AgentIds, BlueprintCredential, ImdsCredential, StaticCredential};
pub use authz::authz_router;
pub use entra::{Claims, EntraVerifier};
pub use identity::{Identity, IdentityError, Owner};
pub use link::link_router;
pub use store::{KubeStore, Link, LinkStore, MemoryStore};
pub use taint::{taint_router, tools_authz_router};

/// The role the mail app's tokens must carry: only people given it may link mail.
pub const MAIL_ROLE: &str = "Botabot.Mail";
/// The role a Botabot sign-in must carry to link, check or unlink.
pub const USER_ROLE: &str = "Botabot.User";
/// Azure's instance metadata service, where the broker's managed identity gets its token.
pub const DEFAULT_IMDS_URL: &str = "http://169.254.169.254";

/// Settings, from the environment in the pod (see [`Config::from_env`]).
#[derive(Clone, Debug)]
pub struct Config {
    /// Audience of the Botabot sign-in tokens (`ENTRA_AUDIENCE`).
    pub entra_audience: String,
    pub mail_tenant_id: String,
    /// The mail app (`botabot-lab-mail`): the link's client, and its tokens' audience.
    pub mail_client_id: String,
    pub mail_client_secret: Secret,
    /// `api://<mail app>/access_as_user`.
    pub mail_scope: String,
    /// Where Entra sends the browser back (`https://<vm>/mail/callback`).
    pub callback_url: String,
    /// `https://login.microsoftonline.com`, or a test stub.
    pub token_base_url: String,
    /// How long a started link may wait for its callback.
    pub link_ttl: Duration,
    /// The agents (`namespace/name`) whose sessions may get a mail token (`MAIL_AGENTS`).
    pub mail_agents: Vec<String>,
    /// Entra Agent ID: the blueprint and each agent's identity (`BLUEPRINT_APP_ID`, `AGENT_IDS`).
    /// `None` until the lab has them: the mail flow works without.
    pub agent_ids: Option<AgentIds>,
    /// The broker's user-assigned managed identity (`UAMI_CLIENT_ID`): the blueprint's credential.
    pub uami_client_id: Option<String>,
    /// `IMDS_URL`, default [`DEFAULT_IMDS_URL`].
    pub imds_url: String,
}

/// The agents that may read mail: `MAIL_AGENTS`, comma-separated `namespace/name`, default
/// `kagent/mail,kagent/mail-probe`. The actor token's audience (`kagent-agent-info`) is shared
/// with other services every agent calls, so the session's agent is checked too: an agent with a
/// way to send data out (the assistant, with Exa) must never be handed a person's mail token.
pub fn mail_agents(setting: Option<&str>) -> Vec<String> {
    let list: Vec<String> =
        setting.unwrap_or("").split(',').map(str::trim).filter(|a| !a.is_empty()).map(String::from).collect();
    if list.is_empty() { vec!["kagent/mail".into(), "kagent/mail-probe".into()] } else { list }
}

impl Config {
    /// `ENTRA_AUDIENCE`, `MAIL_TENANT_ID`, `MAIL_CLIENT_ID`, `MAIL_CLIENT_SECRET`, `MAIL_SCOPE`,
    /// `CALLBACK_URL` (all required), `TOKEN_BASE_URL` (a test override: `http` allowed only
    /// there; default `https://login.microsoftonline.com`) and `MAIL_AGENTS` ([`mail_agents`]).
    /// Agent ID, all three or none: `BLUEPRINT_APP_ID`, `AGENT_IDS` ([`AgentIds::parse`]),
    /// `UAMI_CLIENT_ID`; and `IMDS_URL` (default [`DEFAULT_IMDS_URL`]).
    pub fn from_env() -> anyhow::Result<Config> {
        let var = |k: &str| -> anyhow::Result<String> {
            let v = std::env::var(k).with_context(|| format!("{k} is not set"))?;
            let v = v.trim().to_string();
            if v.is_empty() {
                bail!("{k} is blank");
            }
            Ok(v)
        };
        let tenant = var("MAIL_TENANT_ID")?;
        if !tenant.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.') {
            bail!("MAIL_TENANT_ID must be a tenant id or domain");
        }
        let callback = var("CALLBACK_URL")?;
        if !callback.starts_with("https://") {
            bail!("CALLBACK_URL must be https");
        }
        let token_base_url = match std::env::var("TOKEN_BASE_URL") {
            Ok(v) if !v.trim().is_empty() => v.trim().trim_end_matches('/').to_string(),
            _ => "https://login.microsoftonline.com".to_string(),
        };
        let optional = |k: &str| std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let (blueprint, ids, uami) = (optional("BLUEPRINT_APP_ID"), optional("AGENT_IDS"), optional("UAMI_CLIENT_ID"));
        let agent_ids = match (blueprint, ids, &uami) {
            (None, None, None) => None,
            (Some(blueprint), Some(ids), Some(_)) => {
                let mut ids = AgentIds::parse(&ids)?;
                ids.blueprint = blueprint;
                Some(ids)
            }
            _ => bail!("BLUEPRINT_APP_ID, AGENT_IDS and UAMI_CLIENT_ID go together: set all three or none"),
        };
        let imds_url =
            optional("IMDS_URL").unwrap_or_else(|| DEFAULT_IMDS_URL.into()).trim_end_matches('/').to_string();
        if !matches!(reqwest::Url::parse(&imds_url).map(|u| u.scheme().to_string()).as_deref(), Ok("http" | "https")) {
            bail!("IMDS_URL must be an http(s) URL");
        }
        Ok(Config {
            entra_audience: var("ENTRA_AUDIENCE")?,
            mail_tenant_id: tenant,
            mail_client_id: var("MAIL_CLIENT_ID")?,
            mail_client_secret: Secret::from_env("MAIL_CLIENT_SECRET")?,
            mail_scope: var("MAIL_SCOPE")?,
            callback_url: callback,
            token_base_url,
            link_ttl: Duration::from_secs(600),
            mail_agents: mail_agents(std::env::var("MAIL_AGENTS").ok().as_deref()),
            agent_ids,
            uami_client_id: uami,
            imds_url,
        })
    }

    fn token_url(&self) -> String {
        format!("{}/{}/oauth2/v2.0/token", self.token_base_url.trim_end_matches('/'), self.mail_tenant_id)
    }
}

/// A mail-app access token held for one person.
pub(crate) struct Cached {
    pub token: Secret,
    pub upn: String,
    /// 5 minutes before the token expires.
    pub until: Instant,
}

/// One person's token slot. Its async mutex is held across a refresh, so concurrent calls for
/// the same person wait for one refresh instead of each starting their own (and racing to save
/// the rotated refresh token).
pub(crate) type Slot = Arc<tokio::sync::Mutex<Option<Cached>>>;

/// A link waiting for its callback: who started it, and the PKCE verifier.
pub(crate) struct Pending {
    pub oid: String,
    pub verifier: String,
    pub until: Instant,
}

pub struct Broker<S: LinkStore> {
    config: Config,
    pub(crate) identity: Identity,
    pub(crate) entra: EntraVerifier,
    store: S,
    http: reqwest::Client,
    /// state -> pending link (single use).
    pub(crate) pending: Mutex<HashMap<String, Pending>>,
    /// oid -> token slot.
    slots: Mutex<HashMap<String, Slot>>,
    /// Entra Agent ID: the agents' identities, the blueprint's credential, the token caches.
    pub(crate) agents: Option<agentid::Agents>,
    /// D1: tainted sessions seen, calls held for confirmation, approvals.
    pub(crate) taints: taint::Taints,
}

impl<S: LinkStore> Broker<S> {
    pub fn new(config: Config, identity: Identity, entra: EntraVerifier, store: S) -> anyhow::Result<Arc<Self>> {
        let url = reqwest::Url::parse(&config.token_base_url).context("TOKEN_BASE_URL")?;
        if !matches!(url.scheme(), "https" | "http") {
            bail!("TOKEN_BASE_URL must be http(s)");
        }
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .user_agent(concat!("botabot-ms-broker/", env!("CARGO_PKG_VERSION")))
            .build()?;
        let agents = match (&config.agent_ids, &config.uami_client_id) {
            (None, _) => None,
            (Some(ids), Some(uami)) => {
                if ids.blueprint.is_empty() {
                    bail!("BLUEPRINT_APP_ID is not set");
                }
                Some(agentid::Agents::new(ids.clone(), ImdsCredential::new(&config.imds_url, uami)))
            }
            (Some(_), None) => bail!("UAMI_CLIENT_ID is not set"),
        };
        Ok(Arc::new(Broker {
            config,
            identity,
            entra,
            store,
            http,
            pending: Mutex::new(HashMap::new()),
            slots: Mutex::new(HashMap::new()),
            agents,
            taints: taint::Taints::default(),
        }))
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn store(&self) -> &S {
        &self.store
    }

    pub(crate) fn slot(&self, oid: &str) -> Slot {
        self.slots.lock().unwrap().entry(oid.to_string()).or_default().clone()
    }

    /// Calls the mail app's token endpoint with `form` (the client id and secret are added).
    pub(crate) async fn token_request(&self, form: &[(&str, &str)]) -> Result<TokenReply, TokenError> {
        let c = &self.config;
        let mut body: Vec<(&str, &str)> =
            vec![("client_id", &c.mail_client_id), ("client_secret", c.mail_client_secret.expose_secret())];
        body.extend_from_slice(form);
        self.token_post(&body).await
    }

    /// Posts `body` as it stands to the tenant's token endpoint, and reads the reply.
    pub(crate) async fn token_post(&self, body: &[(&str, &str)]) -> Result<TokenReply, TokenError> {
        let c = &self.config;
        let resp = self
            .http
            .post(c.token_url())
            .form(body)
            .send()
            .await
            // without_url: the URL carries nothing secret, but keep the text short.
            .map_err(|e| TokenError::Unreachable(e.without_url().to_string()))?;
        let status = resp.status().as_u16();
        let data = identity::read_capped(resp, 1 << 20).await.map_err(TokenError::Unreachable)?;
        if status >= 500 {
            return Err(TokenError::Unreachable(format!("Entra returned {status}")));
        }
        #[derive(Deserialize)]
        struct Raw {
            #[serde(default)]
            access_token: String,
            #[serde(default)]
            refresh_token: Option<String>,
            #[serde(default)]
            expires_in: Option<serde_json::Value>,
            #[serde(default)]
            error: String,
            #[serde(default)]
            error_codes: Vec<serde_json::Value>,
        }
        let raw: Raw = serde_json::from_slice(&data)
            .map_err(|_| TokenError::Unreachable(format!("Entra returned {status} with no JSON")))?;
        if status != 200 || !raw.error.is_empty() || raw.access_token.is_empty() {
            let code = if raw.error.is_empty() { format!("HTTP {status}") } else { raw.error };
            // AADSTS65001: the person (or an admin) hasn't consented for this client.
            let no_consent = raw.error_codes.iter().any(|c| c.as_u64() == Some(65001));
            // Only the error code, never its description (it can quote what was sent).
            return Err(match code.as_str() {
                "invalid_grant" | "interaction_required" | "consent_required" => TokenError::Grant(code),
                _ if no_consent => TokenError::Grant(format!("{code} (AADSTS65001)")),
                _ => TokenError::Refused(code),
            });
        }
        Ok(TokenReply {
            access_token: Secret::new(raw.access_token),
            refresh_token: raw.refresh_token.filter(|r| !r.trim().is_empty()).map(Secret::new),
            expires_in: expires_in(raw.expires_in),
        })
    }
}

/// A token reply's `expires_in`: a number, or a string of one (IMDS); 0 when missing.
pub(crate) fn expires_in(v: Option<serde_json::Value>) -> Duration {
    let secs = match v {
        Some(serde_json::Value::Number(n)) => n.as_u64(),
        Some(serde_json::Value::String(s)) => s.trim().parse().ok(),
        _ => None,
    };
    Duration::from_secs(secs.unwrap_or(0))
}

/// What the token endpoint returned. Secrets stay wrapped.
pub(crate) struct TokenReply {
    pub access_token: Secret,
    pub refresh_token: Option<Secret>,
    pub expires_in: Duration,
}

#[derive(Debug)]
pub enum TokenError {
    /// The grant itself is dead (refresh token revoked or expired, consent withdrawn, password
    /// reset, or Entra wants the person to sign in again): only linking again fixes it.
    Grant(String),
    /// Entra refused the broker's request for another reason (its own credential, say).
    Refused(String),
    /// Entra couldn't be reached, or failed.
    Unreachable(String),
}

/// A JSON error body, `{"error": msg}`.
pub(crate) fn error_json(status: axum::http::StatusCode, msg: &str) -> axum::response::Response {
    use axum::response::IntoResponse as _;
    (status, axum::Json(serde_json::json!({ "error": msg }))).into_response()
}

/// The bearer token from an `Authorization` header (`Bearer` in any case), trimmed.
pub(crate) fn bearer(headers: &axum::http::HeaderMap) -> Option<&str> {
    let v = headers.get(axum::http::header::AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, token) = v.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim()).filter(|t| !t.is_empty())
}

#[cfg(test)]
pub(crate) mod testutil;

#[cfg(test)]
mod tests;
