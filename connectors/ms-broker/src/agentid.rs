//! The Entra Agent ID exchange: a token for one agent, acting for one person.
//!
//! 1. The blueprint's credential: ms-broker's SPIRE JWT-SVID, which spiffe-helper keeps in a file
//!    ([`FileCredential`]), audience `api://AzureADTokenExchange`.
//!    The link app trusts the same identity, so the link's redemption and refreshes use it too.
//! 2. **T1**: the blueprint's `client_credentials` grant with that credential as its assertion,
//!    `scope=api://AzureADTokenExchange/.default` and `fmi_path=<agent identity>`. Cached per
//!    agent identity.
//! 3. **OBO**: the agent identity's `jwt-bearer` grant with T1 as its assertion and the person's
//!    token as `assertion`. Cached per (person, agent, scope), so one person's token is never
//!    handed out for another, and concurrent calls for the same key make one request. The scope
//!    comes from the [`Purpose`], never from a caller.
//!
//! "Botabot approvals" is the exception ([`Broker::approvals_token_from`]): its OBO's `assertion`
//! is the app's approval token sent with the Approve request (the sponsor's own token for the
//! blueprint, `api://<blueprint>/access_as_user`: an agent identity takes only assertions issued
//! to its blueprint), never the request's bearer (audience Botabot's server API) and never a token
//! from their stored link; and what it returns is used for that one approve and never cached.
//!
//! Nothing here logs a token, T1, the JWT-SVID or an assertion: only agent names, person oids
//! and scopes.

use std::collections::HashMap;
use std::future::Future;
use std::hash::Hash;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, ensure};
use connector_core::Secret;

use crate::{Broker, LinkStore, PersonToken, Purpose, TokenError, TokenReply};

pub(crate) const JWT_BEARER_ASSERTION: &str = "urn:ietf:params:oauth:client-assertion-type:jwt-bearer";
const OBO_GRANT: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";
pub(crate) const EXCHANGE_SCOPE: &str = "api://AzureADTokenExchange/.default";
/// A "Botabot approvals" token for an approved mail: sent from the sponsor's own mailbox.
pub const APPROVALS_MAIL_SCOPE: &str = "https://graph.microsoft.com/Mail.Send";
/// A "Botabot approvals" token for an approved chat reply: posted in the sponsor's own 1:1 chat
/// with the sender, made if they have none.
pub const APPROVALS_CHAT_SCOPE: &str =
    "https://graph.microsoft.com/ChatMessage.Send https://graph.microsoft.com/Chat.Create";
/// The name "Botabot approvals" goes by in the caches and the log.
pub(crate) const APPROVALS_AGENT: &str = "approvals";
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
    pub(crate) fn new(token: Secret, expires_in: Duration) -> Held {
        Held { token, until: Instant::now() + expires_in.saturating_sub(MARGIN) }
    }

    pub(crate) fn fresh(held: &Option<Held>) -> Option<Secret> {
        held.as_ref().filter(|h| h.until > Instant::now()).map(|h| h.token.clone())
    }
}

pub(crate) type Slot = Arc<tokio::sync::Mutex<Option<Held>>>;

/// Token slots by key. A slot's async mutex is held across its fetch, so concurrent callers for
/// the same key wait for one request instead of each making their own.
pub(crate) struct Slots<K>(Mutex<HashMap<K, Slot>>);

impl<K: Eq + Hash> Slots<K> {
    pub(crate) fn new() -> Self {
        Slots(Mutex::new(HashMap::new()))
    }

    pub(crate) fn get(&self, key: K) -> Slot {
        self.0.lock().unwrap().entry(key).or_default().clone()
    }
}

/// What the broker holds for Agent ID: who the agents are, the blueprint's credential, and the
/// caches.
pub(crate) struct Agents {
    pub ids: AgentIds,
    /// The blueprint's credential, and the link app's.
    pub credential: FileCredential,
    /// agent identity appId -> T1.
    pub(crate) t1: Slots<String>,
    /// (person oid, agent, scope) -> the agent's token for that person.
    obo: Slots<(String, String, String)>,
}

impl Agents {
    pub(crate) fn new(ids: AgentIds, credential: FileCredential) -> Agents {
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
        let scope = purpose.scope(self.config(), agent);
        let Some(identity) = self.agents.ids.identity(agent) else {
            return Err(TokenError::NotSetUp(format!("{agent} has no agent identity")));
        };
        self.obo(agent, identity, person, scope).await
    }

    /// A token for "Botabot approvals" (`APPROVALS_APP_ID`) acting for the sponsor `oid`, for
    /// `scope` ([`APPROVALS_MAIL_SCOPE`] or [`APPROVALS_CHAT_SCOPE`]): how an approved reply is
    /// sent from the sponsor. `assertion` is the approval token of the sponsor's own Approve
    /// request (their blueprint token, already verified as theirs and fresh); the stored link is
    /// never read here, and the token is not cached
    /// (the next approve makes its own exchange, with its own click's token).
    pub(crate) async fn approvals_token_from(
        &self,
        oid: &str,
        assertion: &Secret,
        scope: &str,
    ) -> Result<Secret, TokenError> {
        let identity = self.config().approvals_app_id.as_str();
        if identity.is_empty() {
            return Err(TokenError::NotSetUp("APPROVALS_APP_ID is not set".into()));
        }
        if scope != APPROVALS_MAIL_SCOPE && scope != APPROVALS_CHAT_SCOPE {
            return Err(TokenError::NotSetUp(format!("{scope} is not a Botabot approvals scope")));
        }
        let reply = self.obo_exchange(APPROVALS_AGENT, identity, oid, assertion, scope).await?;
        Ok(reply.access_token)
    }

    /// The OBO for `agent` (its agent identity `identity`) acting for `person`, for `scope`.
    async fn obo(&self, agent: &str, identity: &str, person: &PersonToken, scope: &str) -> Result<Secret, TokenError> {
        let agents = &self.agents;
        let person_oid = person.oid.as_str();
        let slot = agents.obo.get((person_oid.to_string(), agent.to_string(), scope.to_string()));
        let mut held = slot.lock().await;
        if let Some(t) = Held::fresh(&held) {
            return Ok(t);
        }
        let reply = self.obo_exchange(agent, identity, person_oid, &person.token, scope).await?;
        let token = reply.access_token.clone();
        *held = Some(Held::new(reply.access_token, reply.expires_in));
        Ok(token)
    }

    /// One OBO request (not cached): `identity`'s T1 as its credential, `assertion` (the person
    /// `person_oid`'s token) as the user's.
    async fn obo_exchange(
        &self,
        agent: &str,
        identity: &str,
        person_oid: &str,
        assertion: &Secret,
        scope: &str,
    ) -> Result<TokenReply, TokenError> {
        let agents = &self.agents;
        let t1 = self.t1(agents, agent, identity).await?;
        let reply = self
            .token_post(&[
                ("grant_type", OBO_GRANT),
                ("client_id", identity),
                ("client_assertion_type", JWT_BEARER_ASSERTION),
                ("client_assertion", t1.expose_secret()),
                ("assertion", assertion.expose_secret()),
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
        Ok(reply)
    }

    /// T1 for the agent identity `identity`: the blueprint's token, pointed at that identity.
    pub(crate) async fn t1(&self, agents: &Agents, agent: &str, identity: &str) -> Result<Secret, TokenError> {
        self.t1_coded(agents, agent, identity).await.map_err(|(e, _)| e)
    }

    /// [`Broker::t1`], with a refusal's AADSTS number ([`Broker::token_post_coded`]).
    pub(crate) async fn t1_coded(
        &self,
        agents: &Agents,
        agent: &str,
        identity: &str,
    ) -> Result<Secret, (TokenError, Option<u64>)> {
        let slot = agents.t1.get(identity.to_string());
        let mut held = slot.lock().await;
        if let Some(t) = Held::fresh(&held) {
            return Ok(t);
        }
        let assertion = agents.credential.assertion().await.map_err(|e| (e, None))?;
        let reply: TokenReply = self
            .token_post_coded(&[
                ("grant_type", "client_credentials"),
                ("client_id", &agents.ids.blueprint),
                ("client_assertion_type", JWT_BEARER_ASSERTION),
                ("client_assertion", assertion.expose_secret()),
                ("scope", EXCHANGE_SCOPE),
                ("fmi_path", identity),
            ])
            .await
            .map_err(|(e, number)| {
                log::warn!("agent T1 refused: agent={agent}: {e:?}");
                // A failed T1 is the broker's setup, never the person's grant.
                let e = match e {
                    TokenError::Grant(code) | TokenError::Consent(code) => TokenError::Refused(code),
                    other => other,
                };
                (e, number)
            })?;
        let token = reply.access_token.clone();
        *held = Some(Held::new(reply.access_token, reply.expires_in));
        Ok(token)
    }
}
