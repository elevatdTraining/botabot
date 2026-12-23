//! Embers: agents with an agent user of their own (Navi is `navi@insightfullens.com`), who sign in
//! as that user with no stored secret. Three requests to the token endpoint:
//!
//! 1. **T1**, as for every agent ([`crate::agentid`]): the blueprint's `client_credentials` with
//!    ms-broker's SPIRE JWT-SVID, `fmi_path=<agent identity>`. Cached per agent identity.
//! 2. **T2**: the agent identity's own `client_credentials`, T1 as its assertion, for
//!    `api://AzureADTokenExchange/.default`. Cached per agent identity.
//! 3. **user_fic**: the agent identity again with T1 as its assertion, T2 as the agent user's
//!    credential (`user_federated_identity_credential`), `username=<the agent user's UPN>` and the
//!    scope asked for. Cached per (ember, scope).
//!
//! Who the embers are comes from two places: `EMBER_IDS` (`<name>=<agent identity appId>:<agent
//! user oid>:<sponsor oid>`, from the lab's Terraform) and each ember's ConfigMap (`ember.py render`), mounted at
//! `EMBERS_DIR` as `<name>.json`. An ember named in one but not the other stops the broker.
//!
//! Nothing here logs or prints a token, T1, T2 or an assertion: only ember names, oids and scopes.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use connector_core::Secret;
use serde::Deserialize;

use crate::agentid::{EXCHANGE_SCOPE, Held, JWT_BEARER_ASSERTION, Slots};
use crate::{Broker, LinkStore, TokenError};

/// Where the embers' ConfigMaps are mounted, by default.
pub const DEFAULT_EMBERS_DIR: &str = "/etc/embers";
/// `ms-broker ember-check`'s scope when none is given.
pub const DEFAULT_CHECK_SCOPE: &str = "https://graph.microsoft.com/.default";
const USER_FIC_GRANT: &str = "user_fic";

/// One ember: its agent identity, its agent user, and what its ConfigMap says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ember {
    /// The lowercase name (`navi`): the key in `EMBER_IDS` and the file name in `EMBERS_DIR`.
    pub name: String,
    /// The agent identity's appId.
    pub identity: String,
    /// The agent user's object id.
    pub user_oid: String,
    /// The agent user's UPN, its mail address (`navi@insightfullens.com`).
    pub address: String,
    /// The person the ember works for, by UPN (from the ConfigMap): shown, and the calendar and
    /// free/busy address of its tools. Who may answer for the ember is `sponsor_oid`, never this.
    pub sponsor: String,
    /// The sponsor's display name, if the ConfigMap gives one (`sponsor_name`): shown, as in
    /// "Mail in Sam's Inbox".
    pub sponsor_name: Option<String>,
    /// The sponsor's Entra object id (from `EMBER_IDS`): the only one who may answer the ember's
    /// held calls.
    pub sponsor_oid: String,
    /// The events it listens for.
    pub listens: Vec<String>,
    /// What it may do (enforced elsewhere).
    pub can: Vec<String>,
}

impl Ember {
    /// What the sponsor is called where they're named: their display name, or else their
    /// address's local part.
    pub fn sponsor_display(&self) -> String {
        match self.sponsor_name.as_deref().map(str::trim) {
            Some(n) if !n.is_empty() => n.to_string(),
            _ => self.sponsor.trim().split('@').next().unwrap_or("").to_string(),
        }
    }
}

/// The embers, by name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Embers {
    by_name: HashMap<String, Ember>,
}

/// An ember's ConfigMap, `ember.json` (the registry part of `ember.py parse`).
#[derive(Deserialize)]
struct Registry {
    name: String,
    address: String,
    sponsor: String,
    #[serde(default)]
    sponsor_name: Option<String>,
    #[serde(default)]
    listens: Vec<String>,
    #[serde(default)]
    can: Vec<String>,
}

fn guid_ish(v: &str) -> bool {
    !v.is_empty() && v.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

impl Embers {
    /// `EMBER_IDS` (comma-separated `<name>=<agent identity appId>:<agent user oid>:<sponsor oid>`, blank
    /// entries skipped; blank is no embers), each with `<dir>/<name>.json`.
    pub fn load(setting: &str, dir: &Path) -> anyhow::Result<Embers> {
        let mut by_name = HashMap::new();
        for entry in setting.split(',').map(str::trim).filter(|e| !e.is_empty()) {
            let Some((name, ids)) = entry.split_once('=') else {
                bail!("EMBER_IDS entry {entry:?} is not <name>=<agent identity appId>:<agent user oid>:<sponsor oid>");
            };
            let name = name.trim();
            // Also a file name: nothing that could leave `dir`.
            ensure!(
                name.starts_with(|c: char| c.is_ascii_lowercase())
                    && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()),
                "EMBER_IDS entry {entry:?}: the name must be lowercase letters and digits"
            );
            let parts: Vec<&str> = ids.split(':').map(str::trim).collect();
            let [identity, user_oid, sponsor_oid] = parts[..] else {
                bail!("EMBER_IDS entry for {name}: not <agent identity appId>:<agent user oid>:<sponsor oid>");
            };
            ensure!(guid_ish(identity), "EMBER_IDS entry for {name}: the agent identity must be a GUID");
            ensure!(guid_ish(user_oid), "EMBER_IDS entry for {name}: the agent user's oid must be a GUID");
            ensure!(guid_ish(sponsor_oid), "EMBER_IDS entry for {name}: the sponsor's oid must be a GUID");
            ensure!(sponsor_oid != user_oid, "EMBER_IDS entry for {name}: an ember can't sponsor itself");
            let path = dir.join(format!("{name}.json"));
            let raw = std::fs::read(&path)
                .with_context(|| format!("ember {name}: {} (its ConfigMap) can't be read", path.display()))?;
            let reg: Registry = serde_json::from_slice(&raw)
                .with_context(|| format!("ember {name}: {} is not an ember", path.display()))?;
            ensure!(reg.name.to_lowercase() == name, "ember {name}: {} is for {:?}", path.display(), reg.name);
            ensure!(
                reg.address.contains('@') && !reg.sponsor.trim().is_empty(),
                "ember {name}: {} needs an address and a sponsor",
                path.display()
            );
            let ember = Ember {
                name: name.to_string(),
                identity: identity.to_string(),
                user_oid: user_oid.to_string(),
                address: reg.address,
                sponsor: reg.sponsor,
                sponsor_name: reg.sponsor_name,
                sponsor_oid: sponsor_oid.to_string(),
                listens: reg.listens,
                can: reg.can,
            };
            ensure!(by_name.insert(name.to_string(), ember).is_none(), "EMBER_IDS names {name} twice");
        }
        Ok(Embers { by_name })
    }

    pub fn get(&self, name: &str) -> Option<&Ember> {
        self.by_name.get(name)
    }

    /// The ember whose agent user is `oid`.
    pub fn by_oid(&self, oid: &str) -> Option<&Ember> {
        self.by_name.values().find(|e| e.user_oid == oid)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Ember> {
        self.by_name.values()
    }
}

/// The embers' token caches (T1 is the agents' own cache, [`crate::agentid`]).
pub(crate) struct Tokens {
    /// agent identity appId -> T2.
    t2: Slots<String>,
    /// (ember name, scope) -> the agent user's token.
    user: Slots<(String, String)>,
}

impl Default for Tokens {
    fn default() -> Self {
        Tokens { t2: Slots::new(), user: Slots::new() }
    }
}

impl<S: LinkStore> Broker<S> {
    /// A token for `ember`'s agent user, for `scope`.
    pub(crate) async fn ember_token(&self, ember: &Ember, scope: &str) -> Result<Secret, TokenError> {
        let (name, oid, identity) = (ember.name.as_str(), ember.user_oid.as_str(), ember.identity.as_str());
        let slot = self.ember_tokens.user.get((name.to_string(), scope.to_string()));
        let mut held = slot.lock().await;
        if let Some(t) = Held::fresh(&held) {
            return Ok(t);
        }
        let t1 = self.t1_coded(&self.agents, &format!("ember/{name}"), identity).await.map_err(|(e, n)| {
            let e = with_number(e, n);
            log::warn!("ember T1 refused: ember={name}: {e:?}");
            e
        })?;
        let t2 = self.t2(ember, &t1).await?;
        let reply = self
            .token_post_coded(&[
                ("grant_type", USER_FIC_GRANT),
                ("client_id", identity),
                ("client_assertion_type", JWT_BEARER_ASSERTION),
                ("client_assertion", t1.expose_secret()),
                ("user_federated_identity_credential", t2.expose_secret()),
                ("username", &ember.address),
                ("scope", scope),
            ])
            .await;
        let reply = match reply {
            Ok(r) => r,
            Err((e, number)) => {
                if matches!(&e, TokenError::Grant(_)) {
                    // Entra no longer takes the T2: fetch a new one next time.
                    *self.ember_tokens.t2.get(identity.to_string()).lock().await = None;
                }
                let e = with_number(self.ember_refusal(identity, e).await, number);
                log::warn!("ember token refused: ember={name} user={oid} scope={scope}: {e:?}");
                return Err(e);
            }
        };
        log::info!("ember token issued: ember={name} user={oid} scope={scope}");
        let token = reply.access_token.clone();
        *held = Some(Held::new(reply.access_token, reply.expires_in));
        Ok(token)
    }

    /// T2 for `ember`'s agent identity: its own token, with T1 as its credential.
    async fn t2(&self, ember: &Ember, t1: &Secret) -> Result<Secret, TokenError> {
        let identity = ember.identity.as_str();
        let slot = self.ember_tokens.t2.get(identity.to_string());
        let mut held = slot.lock().await;
        if let Some(t) = Held::fresh(&held) {
            return Ok(t);
        }
        let reply = self
            .token_post_coded(&[
                ("grant_type", "client_credentials"),
                ("client_id", identity),
                ("client_assertion_type", JWT_BEARER_ASSERTION),
                ("client_assertion", t1.expose_secret()),
                ("scope", EXCHANGE_SCOPE),
            ])
            .await;
        let reply = match reply {
            Ok(r) => r,
            Err((e, number)) => {
                let e = with_number(self.ember_refusal(identity, e).await, number);
                log::warn!("ember T2 refused: ember={}: {e:?}", ember.name);
                return Err(e);
            }
        };
        let token = reply.access_token.clone();
        *held = Some(Held::new(reply.access_token, reply.expires_in));
        Ok(token)
    }

    /// A step-2 or step-3 refusal, as [`Broker::agent_token`] maps its own: no permission grant is
    /// the lab's setup, and `invalid_client` drops T1. There is no person's link here, so a dead
    /// grant is the broker's setup too, never "link again".
    async fn ember_refusal(&self, identity: &str, e: TokenError) -> TokenError {
        match e {
            TokenError::Consent(code) => TokenError::NotSetUp(code),
            TokenError::Refused(code) if code == "invalid_client" => {
                *self.agents.t1.get(identity.to_string()).lock().await = None;
                TokenError::Refused(code)
            }
            TokenError::Grant(code) => TokenError::Refused(code),
            other => other,
        }
    }
}

/// `e`'s code with Entra's AADSTS number after it (`invalid_grant (AADSTS700211)`): which of
/// the chain's many `invalid_grant`s it was. Only the number, never the description.
fn with_number(e: TokenError, number: Option<u64>) -> TokenError {
    let Some(n) = number else { return e };
    let add = |code: String| if code.contains("AADSTS") { code } else { format!("{code} (AADSTS{n})") };
    match e {
        TokenError::Grant(c) => TokenError::Grant(add(c)),
        TokenError::Consent(c) => TokenError::Consent(add(c)),
        TokenError::NotSetUp(c) => TokenError::NotSetUp(add(c)),
        TokenError::Refused(c) => TokenError::Refused(add(c)),
        TokenError::Unreachable(c) => TokenError::Unreachable(c),
    }
}

/// `ms-broker ember-check <name> [scope]`: signs in as the ember's agent user and describes the
/// token, `upn=… oid=… scp=… aud=…`, from its claims (decoded, not verified: Entra just issued
/// it). Never the token itself.
pub async fn check<S: LinkStore>(broker: &Broker<S>, name: &str, scope: Option<&str>) -> Result<String, TokenError> {
    let Some(ember) = broker.config().embers.get(name).cloned() else {
        return Err(TokenError::NotSetUp(format!("no ember named {name:?} in EMBER_IDS")));
    };
    let token = broker.ember_token(&ember, scope.unwrap_or(DEFAULT_CHECK_SCOPE)).await?;
    let claims: serde_json::Value = token
        .expose_secret()
        .split('.')
        .nth(1)
        .and_then(|p| URL_SAFE_NO_PAD.decode(p.trim_end_matches('=')).ok())
        .and_then(|p| serde_json::from_slice(&p).ok())
        .ok_or_else(|| TokenError::Refused("the token is not a JWT".into()))?;
    // Entra signed in someone, but not the agent user EMBER_IDS names: say so, don't describe it.
    let oid = claims["oid"].as_str().unwrap_or("-");
    if oid != ember.user_oid {
        return Err(TokenError::NotSetUp(format!(
            "the token is for oid {oid}, not {name}'s agent user {} (EMBER_IDS)",
            ember.user_oid
        )));
    }
    let claim = |k: &str| match &claims[k] {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Null => "-".into(),
        other => other.to_string(),
    };
    Ok(format!("upn={} oid={} scp={} aud={}", claim("upn"), claim("oid"), claim("scp"), claim("aud")))
}
