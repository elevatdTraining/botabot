//! The Entra Agent ID exchange: a token for one agent, acting for one person.
//!
//! 1. The blueprint's credential: a SPIRE JWT-SVID that spiffe-helper keeps in a file
//!    ([`FileCredential`]), or the broker's managed identity token from IMDS
//!    ([`ImdsCredential`], until the Azure VM is gone), audience `api://AzureADTokenExchange`.
//!    The link app trusts the same identity, so the link's redemption and refreshes use it too.
//! 2. **T1**: the blueprint's `client_credentials` grant with that credential as its assertion,
//!    `scope=api://AzureADTokenExchange/.default` and `fmi_path=<agent identity>`. Cached per
//!    agent identity.
//! 3. **OBO**: the agent identity's `jwt-bearer` grant with T1 as its assertion and the person's
//!    token as `assertion`. Cached per (person, agent, scope), so one person's token is never
//!    handed out for another, and concurrent calls for the same key make one request. The scope
//!    comes from the [`Purpose`], never from a caller.
//!
//! Nothing here logs a token, T1, the IMDS token or an assertion: only agent names, person oids
//! and scopes.

use std::collections::HashMap;
use std::future::Future;
use std::hash::Hash;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, ensure};
use connector_core::Secret;
use serde::Deserialize;

use crate::{Broker, LinkStore, PersonToken, Purpose, TokenError, TokenReply};

pub(crate) const JWT_BEARER_ASSERTION: &str = "urn:ietf:params:oauth:client-assertion-type:jwt-bearer";
const OBO_GRANT: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";
const EXCHANGE_SCOPE: &str = "api://AzureADTokenExchange/.default";
const EXCHANGE_RESOURCE: &str = "api://AzureADTokenExchange";
/// Cached tokens are used until this long before they expire.
const MARGIN: Duration = Duration::from_secs(60);

/// The blueprint's client credential: an assertion it presents for T1.
pub trait BlueprintCredential: Send + Sync {
    fn assertion(&self) -> impl Future<Output = Result<Secret, TokenError>> + Send;
}

/// A fixed assertion (tests, or a credential minted elsewhere).
pub struct StaticCredential(pub Secret);

impl BlueprintCredential for StaticCredential {
    async fn assertion(&self) -> Result<Secret, TokenError> {
        Ok(self.0.clone())
    }
}

/// The broker's user-assigned managed identity token from IMDS, for `api://AzureADTokenExchange`
/// (the blueprint trusts it as a federated credential). Cached until shortly before it expires.
pub struct ImdsCredential {
    url: String,
    uami_client_id: String,
    http: reqwest::Client,
    cached: tokio::sync::Mutex<Option<Held>>,
}

impl ImdsCredential {
    pub fn new(imds_url: &str, uami_client_id: &str) -> ImdsCredential {
        let http = reqwest::Client::builder()
            // IMDS is link-local: never through a proxy.
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap_or_default();
        ImdsCredential {
            url: format!("{}/metadata/identity/oauth2/token", imds_url.trim_end_matches('/')),
            uami_client_id: uami_client_id.to_string(),
            http,
            cached: tokio::sync::Mutex::new(None),
        }
    }

    async fn fetch(&self) -> Result<Held, TokenError> {
        let resp = self
            .http
            .get(&self.url)
            .query(&[
                ("api-version", "2018-02-01"),
                ("resource", EXCHANGE_RESOURCE),
                ("client_id", self.uami_client_id.as_str()),
            ])
            .header("Metadata", "true")
            .send()
            .await
            .map_err(|e| TokenError::Unreachable(format!("IMDS: {}", e.without_url())))?;
        let status = resp.status().as_u16();
        let data = crate::identity::read_capped(resp, 1 << 20)
            .await
            .map_err(|e| TokenError::Unreachable(format!("IMDS: {e}")))?;
        if status != 200 {
            // IMDS answers 4xx for a wrong client id or a missing identity: a setup problem. But
            // 410 (still starting up) and 429 (throttled) pass, as 5xx does: try again.
            return Err(if status >= 500 || status == 410 || status == 429 {
                TokenError::Unreachable(format!("IMDS returned {status}"))
            } else {
                TokenError::Refused(format!("IMDS returned {status}"))
            });
        }
        #[derive(Deserialize)]
        struct Raw {
            #[serde(default)]
            access_token: String,
            #[serde(default)]
            expires_in: Option<serde_json::Value>,
        }
        let raw: Raw =
            serde_json::from_slice(&data).map_err(|_| TokenError::Unreachable("IMDS returned no JSON".into()))?;
        if raw.access_token.is_empty() {
            return Err(TokenError::Refused("IMDS returned no token".into()));
        }
        Ok(Held::new(Secret::new(raw.access_token), crate::expires_in(raw.expires_in)))
    }
}

impl BlueprintCredential for ImdsCredential {
    async fn assertion(&self) -> Result<Secret, TokenError> {
        let mut held = self.cached.lock().await;
        if let Some(t) = Held::fresh(&held) {
            return Ok(t);
        }
        let new = self.fetch().await?;
        let token = new.token.clone();
        *held = Some(new);
        Ok(token)
    }
}

/// An assertion kept in a file by something else (spiffe-helper writing a SPIRE JWT-SVID). Read
/// on every call, never cached: the file is replaced before the token expires, and a missing or
/// empty file is an error, not a reason to reuse an old token.
pub struct FileCredential {
    pub path: PathBuf,
}

impl FileCredential {
    pub fn new(path: impl Into<PathBuf>) -> FileCredential {
        FileCredential { path: path.into() }
    }
}

impl BlueprintCredential for FileCredential {
    async fn assertion(&self) -> Result<Secret, TokenError> {
        let raw = std::fs::read_to_string(&self.path).map_err(|e| {
            TokenError::Unreachable(format!("credential: assertion file {}: {}", self.path.display(), e.kind()))
        })?;
        let token = raw.trim();
        if token.is_empty() {
            return Err(TokenError::Unreachable(format!(
                "credential: assertion file {} is empty",
                self.path.display()
            )));
        }
        Ok(Secret::new(token.to_string()))
    }
}

/// The credential the broker runs with: the trait has an `impl Future` method, so it can't be a
/// trait object; this picks one at startup.
pub enum Credential {
    File(FileCredential),
    Imds(ImdsCredential),
}

impl BlueprintCredential for Credential {
    async fn assertion(&self) -> Result<Secret, TokenError> {
        match self {
            Credential::File(c) => c.assertion().await,
            Credential::Imds(c) => c.assertion().await,
        }
    }
}

/// The blueprint and the agent identity of each agent (`namespace/name` -> appId).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentIds {
    /// The blueprint's appId (`BLUEPRINT_APP_ID`).
    pub blueprint: String,
    pub map: HashMap<String, String>,
}

impl AgentIds {
    /// `AGENT_IDS`: comma-separated `namespace/name=<appId>` (blank entries skipped). The
    /// blueprint is left blank: it's a setting of its own (`BLUEPRINT_APP_ID`).
    pub fn parse(setting: &str) -> anyhow::Result<AgentIds> {
        let mut map = HashMap::new();
        for entry in setting.split(',').map(str::trim).filter(|e| !e.is_empty()) {
            let Some((agent, id)) = entry.split_once('=') else {
                bail!("AGENT_IDS entry {entry:?} is not namespace/name=<appId>");
            };
            let (agent, id) = (agent.trim(), id.trim());
            let named = agent.split_once('/').is_some_and(|(ns, name)| !ns.is_empty() && !name.is_empty());
            ensure!(named, "AGENT_IDS entry {entry:?}: the agent must be namespace/name");
            ensure!(
                !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'),
                "AGENT_IDS entry for {agent}: the appId must be a GUID"
            );
            ensure!(map.insert(agent.to_string(), id.to_string()).is_none(), "AGENT_IDS names {agent} twice");
        }
        Ok(AgentIds { blueprint: String::new(), map })
    }

    /// The agent identity's appId for `agent` (`namespace/name`), if it has one.
    pub fn identity(&self, agent: &str) -> Option<&str> {
        self.map.get(agent).map(String::as_str)
    }
}

/// A cached token and when to stop using it.
pub(crate) struct Held {
    token: Secret,
    until: Instant,
}

impl Held {
    fn new(token: Secret, expires_in: Duration) -> Held {
        Held { token, until: Instant::now() + expires_in.saturating_sub(MARGIN) }
    }

    fn fresh(held: &Option<Held>) -> Option<Secret> {
        held.as_ref().filter(|h| h.until > Instant::now()).map(|h| h.token.clone())
    }
}

type Slot = Arc<tokio::sync::Mutex<Option<Held>>>;

/// Token slots by key. A slot's async mutex is held across its fetch, so concurrent callers for
/// the same key wait for one request instead of each making their own.
pub(crate) struct Slots<K>(Mutex<HashMap<K, Slot>>);

impl<K: Eq + Hash> Slots<K> {
    fn new() -> Self {
        Slots(Mutex::new(HashMap::new()))
    }

    fn get(&self, key: K) -> Slot {
        self.0.lock().unwrap().entry(key).or_default().clone()
    }
}

/// What the broker holds for Agent ID: who the agents are, the blueprint's credential, and the
/// caches.
pub(crate) struct Agents {
    pub ids: AgentIds,
    /// The blueprint's credential, and the link app's.
    pub credential: Credential,
    /// agent identity appId -> T1.
    t1: Slots<String>,
    /// (person oid, agent, scope) -> the agent's token for that person.
    obo: Slots<(String, String, String)>,
}

impl Agents {
    pub(crate) fn new(ids: AgentIds, credential: Credential) -> Agents {
        Agents { ids, credential, t1: Slots::new(), obo: Slots::new() }
    }
}

impl<S: LinkStore> Broker<S> {
    /// A token for `agent` (`namespace/name`) acting for `person`, for `purpose`'s scope. The
    /// person's oid and token come together from one verified link ([`PersonToken`]): the cache
    /// is keyed by that oid.
    pub(crate) async fn agent_token(
        &self,
        agent: &str,
        person: &PersonToken,
        purpose: Purpose,
    ) -> Result<Secret, TokenError> {
        let agents = &self.agents;
        let scope = purpose.scope(self.config());
        let Some(identity) = agents.ids.identity(agent) else {
            return Err(TokenError::NotSetUp(format!("{agent} has no agent identity")));
        };
        let person_oid = person.oid.as_str();
        let slot = agents.obo.get((person_oid.to_string(), agent.to_string(), scope.to_string()));
        let mut held = slot.lock().await;
        if let Some(t) = Held::fresh(&held) {
            return Ok(t);
        }
        let t1 = self.t1(agents, agent, identity).await?;
        let reply = self
            .token_post(&[
                ("grant_type", OBO_GRANT),
                ("client_id", identity),
                ("client_assertion_type", JWT_BEARER_ASSERTION),
                ("client_assertion", t1.expose_secret()),
                ("assertion", person.token.expose_secret()),
                ("scope", scope),
                ("requested_token_use", "on_behalf_of"),
            ])
            .await;
        let reply = match reply {
            Ok(r) => r,
            Err(e) => {
                log::warn!("agent token refused: agent={agent} person={person_oid} scope={scope}: {e:?}");
                return Err(match e {
                    // The agent identity has no permission grant for this scope: the lab's setup.
                    TokenError::Consent(code) => TokenError::NotSetUp(code),
                    TokenError::Refused(code) if code == "invalid_client" => {
                        // Entra no longer takes the T1: fetch a new one next time. (Only then: a
                        // T1 is good for an hour, and other failures say nothing about it.)
                        *agents.t1.get(identity.to_string()).lock().await = None;
                        TokenError::Refused(code)
                    }
                    other => other,
                });
            }
        };
        log::info!("agent token issued: agent={agent} person={person_oid} scope={scope}");
        let token = reply.access_token.clone();
        *held = Some(Held::new(reply.access_token, reply.expires_in));
        Ok(token)
    }

    /// T1 for the agent identity `identity`: the blueprint's token, pointed at that identity.
    async fn t1(&self, agents: &Agents, agent: &str, identity: &str) -> Result<Secret, TokenError> {
        let slot = agents.t1.get(identity.to_string());
        let mut held = slot.lock().await;
        if let Some(t) = Held::fresh(&held) {
            return Ok(t);
        }
        let assertion = agents.credential.assertion().await?;
        let reply: TokenReply = self
            .token_post(&[
                ("grant_type", "client_credentials"),
                ("client_id", &agents.ids.blueprint),
                ("client_assertion_type", JWT_BEARER_ASSERTION),
                ("client_assertion", assertion.expose_secret()),
                ("scope", EXCHANGE_SCOPE),
                ("fmi_path", identity),
            ])
            .await
            .map_err(|e| {
                log::warn!("agent T1 refused: agent={agent}: {e:?}");
                // A failed T1 is the broker's setup, never the person's grant.
                match e {
                    TokenError::Grant(code) | TokenError::Consent(code) => TokenError::Refused(code),
                    other => other,
                }
            })?;
        let token = reply.access_token.clone();
        *held = Some(Held::new(reply.access_token, reply.expires_in));
        Ok(token)
    }
}
