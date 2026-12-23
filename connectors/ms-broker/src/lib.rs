//! ms-broker: the Microsoft 365 broker. Each person connects Microsoft 365 once, to Botabot's Entra
//! Agent ID blueprint; the broker turns that one link into a token for one agent acting for that
//! person, for one purpose.
//!
//! - **Linking** (`:8080`, through the Entra-checked `kagent` gateway): auth code + PKCE, run by
//!   the broker itself with the link app (`botabot-lab-link`, `LINK_APP_ID`) as the client and the
//!   broker's managed identity token as its credential, for `api://<blueprint>/access_as_user`. The
//!   refresh token goes from Entra straight here. The account that signs in must be the account
//!   that started the link.
//! - **ext_authz, one listener per [`Purpose`]** (`:8081` for the `mail` gateway, `:8082` for the
//!   `delegate` gateway): the session's actor token -> kagent -> the person who created the
//!   session and the calling agent -> the person's token for the blueprint (refresh grant) -> the
//!   three-step Agent ID exchange ([`agentid`]) -> `authorization: Bearer <agent token>`.
//! - **Taint and confirmations** (D1, [`taint`]): `:8083` for `delegate-mcp` and `git-broker`,
//!   `:8084` for the tools gateway's ext_authz, and the person's confirmations on `:8080`.
//! - **Embers' tools** (`:8085`, [`ember_tools`]): the MCP server an ember's session calls, with
//!   the ember's own Graph token kept here; its records in [`ember_store`].
//! - **The sponsor's cards** ([`ember_cards`], on `:8080`): approve (mail and chat both sent from
//!   the sponsor, through "Botabot approvals", with the app's approval token), edit, decline.
//! - **Waking embers** ([`ember_source`]): every minute, as each ember, its new mail and chat
//!   messages go to the event broker's `/ingest`; the event broker calls back on `:8086`
//!   (`POST /ember/wake`), which starts or continues the thread's kagent session as the ember.
//!
//! The rules it keeps (from git-broker): reachable only through a gateway; never acts as itself;
//! unlinked people get nothing; one audit line per decision, never a token.

pub mod agentid;
pub mod authz;
pub mod ember;
pub mod ember_cards;
pub mod ember_source;
pub mod ember_store;
pub mod ember_tools;
pub mod entra;
pub mod identity;
pub mod link;
pub mod shown;
pub mod store;
pub mod taint;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use connector_core::Secret;
use serde::Deserialize;

pub use agentid::{AgentIds, BlueprintCredential, FileCredential, StaticCredential};
pub use authz::authz_router;
pub use ember::{Ember, Embers};
pub use ember_source::ember_wake_router;
pub use ember_tools::ember_tools_router;
pub use entra::{Claims, EntraVerifier};
pub use identity::{Identity, IdentityError, Owner, OwnerKind};
pub use link::link_router;
pub use store::{Counts, KubeStore, Link, LinkStore, MemoryStore};
pub use taint::{CHARTS_PATH, taint_router, tools_authz_router};

/// The role a Botabot sign-in must carry to link, check or unlink.
pub const USER_ROLE: &str = "Botabot.User";
/// What a mail agent's token is for. Fixed here: no caller chooses a scope.
pub const GRAPH_MAIL_SCOPE: &str = "https://graph.microsoft.com/Mail.Read";
/// What a mail agent that may also read the calendar gets (`CALENDAR_AGENTS`).
pub const GRAPH_MAIL_CALENDAR_SCOPE: &str =
    "https://graph.microsoft.com/Mail.Read https://graph.microsoft.com/Calendars.Read";

/// What an ext_authz listener hands out tokens for. Each purpose has its own listener, its own
/// allowed callers and its own scope, all fixed by the broker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Purpose {
    /// `:8081`, the `mail` gateway: callers `MAIL_AGENTS`, scope Graph `Mail.Read`, plus `Calendars.Read` for `CALENDAR_AGENTS`.
    Mail,
    /// `:8082`, the `delegate` gateway: callers `DELEGATE_FROM`, scope `SERVER_SCOPE`.
    Delegate,
}

impl Purpose {
    pub fn name(self) -> &'static str {
        match self {
            Purpose::Mail => "mail",
            Purpose::Delegate => "delegate",
        }
    }

    /// The agents (`namespace/name`) whose sessions may get a token for this purpose.
    pub fn callers(self, c: &Config) -> &[String] {
        match self {
            Purpose::Mail => &c.mail_agents,
            Purpose::Delegate => &c.delegate_from,
        }
    }

    /// The scope of the agent token for this purpose.
    pub fn scope<'a>(self, c: &'a Config, agent: &str) -> &'a str {
        match self {
            Purpose::Mail if c.calendar_agents.iter().any(|a| a == agent) => GRAPH_MAIL_CALENDAR_SCOPE,
            Purpose::Mail => GRAPH_MAIL_SCOPE,
            Purpose::Delegate => &c.server_scope,
        }
    }
}

/// Settings, from the environment in the pod (see [`Config::from_env`]).
#[derive(Clone, Debug)]
pub struct Config {
    /// Audience of the Botabot sign-in tokens (`ENTRA_AUDIENCE`).
    pub entra_audience: String,
    /// `TENANT_ID`.
    pub tenant_id: String,
    /// The link app (`botabot-lab-link`, `LINK_APP_ID`): the link's authorization-code client.
    pub link_app_id: String,
    /// Where Entra sends the browser back (`https://<vm>/link/m365/callback`).
    pub callback_url: String,
    /// `https://login.microsoftonline.com`, or a test stub.
    pub token_base_url: String,
    /// `https://graph.microsoft.com` (`GRAPH_BASE_URL`, a test override): where the embers' tools
    /// call Graph, as `<base>/v1.0/...`.
    pub graph_base_url: String,
    /// How long a started link may wait for its callback.
    pub link_ttl: Duration,
    /// The agents whose sessions may get a mail token (`MAIL_AGENTS`).
    pub mail_agents: Vec<String>,
    /// The mail agents whose token also carries `Calendars.Read` (`CALENDAR_AGENTS`): the
    /// agent's Entra identity must hold that consent, so no other agent is asked for it.
    pub calendar_agents: Vec<String>,
    /// The agents whose sessions may delegate (`DELEGATE_FROM`).
    pub delegate_from: Vec<String>,
    /// The agents whose sessions may call a tool on the charts route (`CHARTS_FROM`).
    pub charts_from: Vec<String>,
    /// The Botabot server API's scope, `api://<server>/access_as_user` (`SERVER_SCOPE`).
    pub server_scope: String,
    /// The blueprint and each agent's identity (`BLUEPRINT_APP_ID`, `AGENT_IDS`).
    pub agent_ids: AgentIds,
    /// `BLUEPRINT_ASSERTION_FILE`: a file holding ms-broker's SPIRE JWT-SVID (kept fresh by
    /// spiffe-helper), presented as the blueprint's and the link app's client assertion.
    pub assertion_file: std::path::PathBuf,
    /// `PERSON_CLIENTS`: the apps a person's own Botabot sign-in comes from (the desktop app, and
    /// Azure CLI for the lab's scripts), by appId. The person-only routes take a token only when
    /// its `azp` (or v1 `appid`) is one of these: an agent identity's on-behalf-of token names
    /// the person's oid and role too, and must never act as them. Never an agent identity or the
    /// blueprint.
    pub person_clients: Vec<String>,
    /// The `kagent` gateway (`KAGENT_GATEWAY_URL`, default
    /// [`DEFAULT_KAGENT_GATEWAY_URL`]): whether a conversation is the caller's is asked there, with
    /// the caller's own token, as meter does (`/link/taint/summary`).
    pub kagent_gateway_url: String,
    /// The event broker's in-cluster `/ingest` (`INGEST_URL`, default [`DEFAULT_INGEST_URL`]):
    /// where the embers' Graph source posts each new message's event.
    pub ingest_url: String,
    /// The embers: `EMBER_IDS` and their ConfigMaps in `EMBERS_DIR` ([`Embers::load`]).
    pub embers: Embers,
    /// "Botabot approvals" (`APPROVALS_APP_ID`, required with `EMBER_IDS`): the agent identity
    /// whose grant is exactly `Mail.Send ChatMessage.Send Chat.Create`. It sends an ember's
    /// approved reply from the sponsor who approved it, with that click's own sign-in
    /// ([`ember_cards`]). Blank when there are no embers.
    pub approvals_app_id: String,
}

/// Microsoft Graph.
pub const DEFAULT_GRAPH_BASE_URL: &str = "https://graph.microsoft.com";

/// The event broker's ingest, in the cluster.
pub const DEFAULT_INGEST_URL: &str = "http://event-broker.events.svc.cluster.local:8081/ingest";

/// The `kagent` gateway, in the cluster.
pub const DEFAULT_KAGENT_GATEWAY_URL: &str = "http://kagent.agentgateway-system.svc.cluster.local:8083";

fn agent_list(setting: Option<&str>, default: &[&str]) -> Vec<String> {
    let list: Vec<String> =
        setting.unwrap_or("").split(',').map(str::trim).filter(|a| !a.is_empty()).map(String::from).collect();
    if list.is_empty() { default.iter().map(|a| a.to_string()).collect() } else { list }
}

/// The agents that may read mail: `MAIL_AGENTS`, comma-separated `namespace/name`, default
/// `kagent/mail,kagent/mail-probe`. The actor token's audience (`kagent-agent-info`) is shared
/// with other services every agent calls, so the session's agent is checked too: an agent with a
/// way to send data out (the assistant, with Exa) must never be handed a mail token.
pub fn mail_agents(setting: Option<&str>) -> Vec<String> {
    agent_list(setting, &["kagent/mail", "kagent/mail-probe"])
}

/// The mail agents that may also read the calendar: `CALENDAR_AGENTS`, default `kagent/mail`
/// (not `kagent/mail-probe`, whose identity has no calendar consent).
pub fn calendar_agents(setting: Option<&str>) -> Vec<String> {
    agent_list(setting, &["kagent/mail"])
}

/// The agents that may delegate: `DELEGATE_FROM`, default `kagent/assistant,kagent/probe`.
pub fn delegate_from(setting: Option<&str>) -> Vec<String> {
    agent_list(setting, &["kagent/assistant", "kagent/probe"])
}

/// The agents that may call `show_chart` (any tool on the charts route, [`CHARTS_PATH`]):
/// `CHARTS_FROM`, default `kagent/assistant,kagent/forge` (Forge shows the charts it makes;
/// the probe, which holds the same origin, is the agent the isolation check proves refused).
pub fn charts_from(setting: Option<&str>) -> Vec<String> {
    agent_list(setting, &["kagent/assistant", "kagent/forge"])
}

/// An id that goes into a URL: letters, digits, `-` and `.` only.
fn plain_id(v: &str) -> bool {
    v.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
}

/// `api://<appId or name>/<scope name>`: one scope on one API, nothing else (no spaces, no
/// `.default`, no second scope).
fn api_scope(v: &str) -> bool {
    let Some((api, name)) = v.strip_prefix("api://").and_then(|r| r.split_once('/')) else {
        return false;
    };
    !api.is_empty()
        && plain_id(api)
        && !name.is_empty()
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

impl Config {
    /// From the process environment; see [`Config::from_lookup`].
    pub fn from_env() -> anyhow::Result<Config> {
        Config::from_lookup(|k| std::env::var(k).ok())
    }

    /// Required: `ENTRA_AUDIENCE`, `TENANT_ID`, `CALLBACK_URL` (https), and Agent ID's settings,
    /// which only work together: `BLUEPRINT_APP_ID`, `AGENT_IDS` ([`AgentIds::parse`]),
    /// `BLUEPRINT_ASSERTION_FILE`, `LINK_APP_ID`, `SERVER_SCOPE`, `PERSON_CLIENTS`. Optional: `MAIL_AGENTS` ([`mail_agents`]),
    /// `DELEGATE_FROM` ([`delegate_from`]), `CHARTS_FROM` ([`charts_from`]),
    /// `KAGENT_GATEWAY_URL` (default [`DEFAULT_KAGENT_GATEWAY_URL`]), `INGEST_URL` (default
    /// [`DEFAULT_INGEST_URL`]), `EMBER_IDS` with
    /// `EMBERS_DIR` (default [`ember::DEFAULT_EMBERS_DIR`]; see [`Embers::load`]) and
    /// `APPROVALS_APP_ID` (required with `EMBER_IDS`), and
    /// `TOKEN_BASE_URL` (a test override; default `https://login.microsoftonline.com`) and
    /// `GRAPH_BASE_URL` (a test override; default `https://graph.microsoft.com`).
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> anyhow::Result<Config> {
        let optional = |k: &str| get(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let var = |k: &str| -> anyhow::Result<String> {
            match get(k) {
                None => bail!("{k} is not set"),
                Some(v) if v.trim().is_empty() => bail!("{k} is blank"),
                Some(v) => Ok(v.trim().to_string()),
            }
        };
        let tenant = var("TENANT_ID")?;
        if !plain_id(&tenant) {
            bail!("TENANT_ID must be a tenant id or domain");
        }
        let callback = var("CALLBACK_URL")?;
        if !callback.starts_with("https://") {
            bail!("CALLBACK_URL must be https");
        }
        let blueprint = var("BLUEPRINT_APP_ID")?;
        if !plain_id(&blueprint) {
            bail!("BLUEPRINT_APP_ID must be an appId");
        }
        let mut agent_ids = AgentIds::parse(&var("AGENT_IDS")?)?;
        if agent_ids.map.is_empty() {
            bail!("AGENT_IDS names no agent");
        }
        agent_ids.blueprint = blueprint;
        let link_app_id = var("LINK_APP_ID")?;
        if !plain_id(&link_app_id) {
            bail!("LINK_APP_ID must be an appId");
        }
        let url_setting = |k: &str, default: &str| -> anyhow::Result<String> {
            let v = optional(k).unwrap_or_else(|| default.into()).trim_end_matches('/').to_string();
            if !matches!(reqwest::Url::parse(&v).map(|u| u.scheme().to_string()).as_deref(), Ok("http" | "https")) {
                bail!("{k} must be an http(s) URL");
            }
            Ok(v)
        };
        let assertion_file = std::path::PathBuf::from(var("BLUEPRINT_ASSERTION_FILE")?);
        let embers = match optional("EMBER_IDS") {
            None => Embers::default(),
            Some(ids) => {
                let dir = optional("EMBERS_DIR").unwrap_or_else(|| ember::DEFAULT_EMBERS_DIR.into());
                Embers::load(&ids, std::path::Path::new(&dir))?
            }
        };
        let approvals_app_id = optional("APPROVALS_APP_ID").unwrap_or_default();
        if embers.iter().next().is_some() && approvals_app_id.is_empty() {
            bail!("APPROVALS_APP_ID is not set: embers need it (their approved mail is sent through it)");
        }
        if !plain_id(&approvals_app_id) {
            bail!("APPROVALS_APP_ID must be an appId");
        }
        if !approvals_app_id.is_empty()
            && (approvals_app_id == agent_ids.blueprint
                || agent_ids.map.values().any(|a| *a == approvals_app_id)
                || embers.iter().any(|e| e.identity == approvals_app_id))
        {
            bail!("APPROVALS_APP_ID must be its own agent identity, not the blueprint, an agent's or an ember's");
        }
        Ok(Config {
            entra_audience: var("ENTRA_AUDIENCE")?,
            tenant_id: tenant,
            link_app_id,
            callback_url: callback,
            token_base_url: url_setting("TOKEN_BASE_URL", "https://login.microsoftonline.com")?,
            graph_base_url: url_setting("GRAPH_BASE_URL", DEFAULT_GRAPH_BASE_URL)?,
            link_ttl: Duration::from_secs(600),
            mail_agents: mail_agents(get("MAIL_AGENTS").as_deref()),
            calendar_agents: calendar_agents(get("CALENDAR_AGENTS").as_deref()),
            delegate_from: delegate_from(get("DELEGATE_FROM").as_deref()),
            charts_from: charts_from(get("CHARTS_FROM").as_deref()),
            server_scope: {
                let scope = var("SERVER_SCOPE")?;
                if !api_scope(&scope) {
                    bail!("SERVER_SCOPE must be api://<server appId>/<scope>, like api://<id>/access_as_user");
                }
                scope
            },
            person_clients: {
                let list: Vec<String> = var("PERSON_CLIENTS")?
                    .split(',')
                    .map(str::trim)
                    .filter(|c| !c.is_empty())
                    .map(String::from)
                    .collect();
                if list.is_empty() || !list.iter().all(|c| plain_id(c)) {
                    bail!("PERSON_CLIENTS must list appIds, comma-separated");
                }
                if let Some(c) = list.iter().find(|c| {
                    **c == agent_ids.blueprint
                        || agent_ids.map.values().any(|a| a == *c)
                        || embers.iter().any(|e| e.identity == **c)
                        || **c == approvals_app_id
                }) {
                    bail!(
                        "PERSON_CLIENTS names {c}, an agent identity or the blueprint: agents never act as the person"
                    );
                }
                list
            },
            agent_ids,
            assertion_file,
            kagent_gateway_url: url_setting("KAGENT_GATEWAY_URL", DEFAULT_KAGENT_GATEWAY_URL)?,
            ingest_url: url_setting("INGEST_URL", DEFAULT_INGEST_URL)?,
            embers,
            approvals_app_id,
        })
    }

    /// `api://<server>/.default`, from `SERVER_SCOPE` (`api://<server>/access_as_user`): what an
    /// ember's token for the `kagent` gateway is for.
    pub fn server_default_scope(&self) -> String {
        match self.server_scope.rsplit_once('/') {
            Some((api, _)) => format!("{api}/.default"),
            None => self.server_scope.clone(),
        }
    }

    /// `api://<blueprint>/access_as_user`: what the link asks for, and the person's token is for.
    pub fn blueprint_scope(&self) -> String {
        format!("api://{}/access_as_user", self.agent_ids.blueprint)
    }

    fn login_url(&self, endpoint: &str) -> String {
        format!("{}/{}/oauth2/v2.0/{endpoint}", self.token_base_url.trim_end_matches('/'), self.tenant_id)
    }
}

/// A person's own token for the blueprint, with the oid it was verified to name: the two only
/// ever travel together, so an agent token is never asked for one person with another's token.
#[derive(Clone)]
pub(crate) struct PersonToken {
    pub oid: String,
    pub token: Secret,
}

/// A person's token held until 5 minutes before it expires.
pub(crate) struct Cached {
    pub person: PersonToken,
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
    /// To the `kagent` gateway with a person's own token: no redirects, no proxy from the
    /// environment (the token must not go elsewhere).
    pub(crate) gateway: reqwest::Client,
    /// state -> pending link (single use).
    pub(crate) pending: Mutex<HashMap<String, Pending>>,
    /// oid -> token slot.
    slots: Mutex<HashMap<String, Slot>>,
    /// Entra Agent ID: the agents' identities, the SPIRE credential, the caches.
    pub(crate) agents: agentid::Agents,
    /// The embers' T2s and agent-user tokens.
    pub(crate) ember_tokens: ember::Tokens,
    /// One lock per ember request, held while its card changes.
    pub(crate) ember_locks: ember_store::Locks,
    /// D1: tainted sessions seen, calls held for confirmation, approvals.
    pub(crate) taints: taint::Taints,
}

impl<S: LinkStore> Broker<S> {
    pub fn new(config: Config, identity: Identity, entra: EntraVerifier, store: S) -> anyhow::Result<Arc<Self>> {
        let url = reqwest::Url::parse(&config.token_base_url).context("TOKEN_BASE_URL")?;
        if !matches!(url.scheme(), "https" | "http") {
            bail!("TOKEN_BASE_URL must be http(s)");
        }
        if config.agent_ids.blueprint.is_empty() || config.link_app_id.is_empty() {
            bail!("BLUEPRINT_APP_ID and LINK_APP_ID are required");
        }
        if config.assertion_file.as_os_str().is_empty() {
            bail!("BLUEPRINT_ASSERTION_FILE is required");
        }
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .user_agent(concat!("botabot-ms-broker/", env!("CARGO_PKG_VERSION")))
            .build()?;
        let gateway = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .build()?;
        let credential = FileCredential::new(&config.assertion_file);
        let agents = agentid::Agents::new(config.agent_ids.clone(), credential);
        Ok(Arc::new(Broker {
            config,
            identity,
            entra,
            store,
            http,
            gateway,
            pending: Mutex::new(HashMap::new()),
            slots: Mutex::new(HashMap::new()),
            agents,
            ember_tokens: ember::Tokens::default(),
            ember_locks: ember_store::Locks::default(),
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

    /// Calls the token endpoint as the link app with `form`: its client id and its credential
    /// (the managed identity's token, as a client assertion) are added.
    pub(crate) async fn link_token_request(&self, form: &[(&str, &str)]) -> Result<TokenReply, TokenError> {
        let assertion = self.agents.credential.assertion().await?;
        let mut body: Vec<(&str, &str)> = vec![
            ("client_id", &self.config.link_app_id),
            ("client_assertion_type", agentid::JWT_BEARER_ASSERTION),
            ("client_assertion", assertion.expose_secret()),
        ];
        body.extend_from_slice(form);
        self.token_post(&body).await
    }

    /// Whose session `actor` (the bare actor token) belongs to, with its kind: an ember's when the
    /// creator's oid is a registered ember's agent user, otherwise a person's (whose link, or its
    /// absence, decides the rest as before). Every request that names its session by actor token
    /// comes through here.
    pub async fn resolve(&self, actor: &str) -> Result<Owner, IdentityError> {
        let mut owner = self.identity.owner(actor).await?;
        owner.kind = match self.config.embers.by_oid(&owner.creator) {
            Some(e) => OwnerKind::Ember(e.name.clone()),
            None => OwnerKind::Person,
        };
        Ok(owner)
    }

    /// Verifies a person's token for the blueprint (audience the blueprint's appId or
    /// `api://<appId>`; no role: the blueprint has none). The oid it names is the person.
    pub(crate) async fn verify_person_token(&self, token: &str) -> Result<Claims, String> {
        let bp = &self.config.agent_ids.blueprint;
        self.entra.verify_for(token, &[bp, &format!("api://{bp}")], None).await
    }

    /// Posts `body` as it stands to the tenant's token endpoint, and reads the reply.
    pub(crate) async fn token_post(&self, body: &[(&str, &str)]) -> Result<TokenReply, TokenError> {
        self.token_post_coded(body).await.map_err(|(e, _)| e)
    }

    /// [`Broker::token_post`], with a refusal's first AADSTS number (`error_codes`) beside the
    /// error: a number, safe to show, unlike the description.
    pub(crate) async fn token_post_coded(
        &self,
        body: &[(&str, &str)],
    ) -> Result<TokenReply, (TokenError, Option<u64>)> {
        let c = &self.config;
        let resp = self
            .http
            .post(c.login_url("token"))
            .form(body)
            .send()
            .await
            // without_url: the URL carries nothing secret, but keep the text short.
            .map_err(|e| (TokenError::Unreachable(e.without_url().to_string()), None))?;
        let status = resp.status().as_u16();
        let data = identity::read_capped(resp, 1 << 20).await.map_err(|e| (TokenError::Unreachable(e), None))?;
        if status >= 500 {
            return Err((TokenError::Unreachable(format!("Entra returned {status}")), None));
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
            .map_err(|_| (TokenError::Unreachable(format!("Entra returned {status} with no JSON")), None))?;
        if status != 200 || !raw.error.is_empty() || raw.access_token.is_empty() {
            let code = if raw.error.is_empty() { format!("HTTP {status}") } else { raw.error };
            // AADSTS65001: nobody consented for this client to this scope.
            let no_consent = raw.error_codes.iter().any(|c| c.as_u64() == Some(65001));
            let number = raw.error_codes.iter().find_map(|c| c.as_u64());
            // Only the error code, never its description (it can quote what was sent).
            let e = match code.as_str() {
                _ if no_consent => TokenError::Consent(format!("{code} (AADSTS65001)")),
                "invalid_grant" | "interaction_required" | "consent_required" => TokenError::Grant(code),
                _ => TokenError::Refused(code),
            };
            return Err((e, number));
        }
        Ok(TokenReply {
            access_token: Secret::new(raw.access_token),
            refresh_token: raw.refresh_token.filter(|r| !r.trim().is_empty()).map(Secret::new),
            expires_in: expires_in(raw.expires_in),
        })
    }
}

/// A token reply's `expires_in`: a number, or a string of one; 0 when missing.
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
    /// AADSTS65001: no consent for this client to this scope. For the link app, the person links
    /// again; for an agent identity, it's the lab's setup (its permission grant is missing).
    Consent(String),
    /// The agent has no identity, or its identity has no permission grant: the lab's setup, not
    /// the person's link. Only from `Broker::agent_token`.
    NotSetUp(String),
    /// Entra refused the broker's request for another reason (its own credential, say).
    Refused(String),
    /// Entra couldn't be reached, or failed.
    Unreachable(String),
}

/// A logger that never passes on rmcp's `trace` records, whatever `RUST_LOG` says: rmcp logs every
/// JSON-RPC payload at `trace`, which on the embers' tools listener is mail and chat text and the
/// tools' arguments. Everything else goes to the inner logger.
pub struct NoRmcpTrace<L>(pub L);

fn is_rmcp_trace(m: &log::Metadata) -> bool {
    m.level() == log::Level::Trace && (m.target() == "rmcp" || m.target().starts_with("rmcp::"))
}

impl<L: log::Log> log::Log for NoRmcpTrace<L> {
    fn enabled(&self, m: &log::Metadata) -> bool {
        !is_rmcp_trace(m) && self.0.enabled(m)
    }
    fn log(&self, r: &log::Record) {
        if !is_rmcp_trace(r.metadata()) {
            self.0.log(r);
        }
    }
    fn flush(&self) {
        self.0.flush();
    }
}

/// `env_logger` from `RUST_LOG` (`info` by default), behind [`NoRmcpTrace`].
pub fn init_logging() {
    let logger = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).build();
    let max = logger.filter();
    if log::set_boxed_logger(Box::new(NoRmcpTrace(logger))).is_ok() {
        log::set_max_level(max);
    }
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
