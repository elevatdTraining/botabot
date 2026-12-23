//! ext_authz, one listener per [`Purpose`]: `:8081` for the `mail` gateway, `:8082` for the
//! `delegate` gateway (any method and path on each).
//!
//! The gateway forwards only the request's `Authorization`, which Substrate's egress set to the
//! session's actor token. The broker finds whose session it is and which agent runs it (kagent),
//! takes that person's link, and does the Agent ID exchange for that agent and the purpose's
//! scope. It answers 200 with `authorization: Bearer <agent token>`, and for `delegate` also
//! `x-botabot-caller: <namespace/agent>` and `x-botabot-session: <session>`. The person's own
//! token never leaves the broker. Everything else is a denial the agent can act on:
//!
//! | case | answer |
//! |---|---|
//! | no actor token, or kagent doesn't accept it | 401 `no session identity on this request` |
//! | the session wasn't created by a signed-in person | 403 |
//! | the session is an ember's (its creator is the ember's agent user) | 403 `embers can't use <purpose>` |
//! | the session's agent isn't one of the purpose's callers | 403 `<agent> may not use <purpose>` |
//! | the person hasn't connected Microsoft 365 | 403 [`UNLINKED`] |
//! | the link no longer works (`invalid_grant`) | 403 [`EXPIRED`] |
//! | the agent's exchange got a grant error other than a missing grant | 403 [`AGENT_REFUSED`] |
//! | the agent has no identity or no permission grant (AADSTS65001) | 403 [`NOT_SET_UP`] |
//! | kagent, Entra, the credential file or the store can't be reached | 502 |
//!
//! The person's token is cached per person until 5 minutes before it expires. A refresh happens
//! under that person's slot lock, so concurrent calls make one refresh, and the rotated refresh
//! token Entra returns is saved before anyone else can use the old one. Agent tokens are cached per
//! (person, agent, scope) in [`crate::agentid`].

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};

use connector_core::Secret;

use crate::identity::{IdentityError, Owner, OwnerKind};
use crate::store::{Link, LinkStore};
use crate::{Broker, Cached, PersonToken, Purpose, TokenError, bearer, error_json};

pub const NO_ACTOR: &str = "no session identity on this request";
/// The app matches "hasn't connected Microsoft 365" to show its Connect card.
pub const UNLINKED: &str =
    "the person hasn't connected Microsoft 365 yet: ask them to choose Connect Microsoft 365 in Botabot";
pub const EXPIRED: &str =
    "the person's Microsoft 365 connection has expired: ask them to choose Connect Microsoft 365 in Botabot again";
pub const NOT_SET_UP: &str = "this agent isn't set up for Microsoft 365 yet; tell the lab's admin";
/// The agent's exchange got a grant error (not a consent gap): connecting again may fix it, or not.
pub const AGENT_REFUSED: &str = "Microsoft 365 refused this agent for the person: try Connect Microsoft 365 again; if that doesn't help, tell the lab's admin";

/// The ext_authz listener's routes for `purpose`: every method and path.
pub fn authz_router<S: LinkStore>(broker: Arc<Broker<S>>, purpose: Purpose) -> Router {
    Router::new().fallback(check::<S>).with_state((broker, purpose))
}

/// Why a request gets no token.
pub(crate) enum Denied {
    Unlinked,
    /// The person's refresh grant is dead; Entra's error code.
    Expired(String),
    NotSetUp,
    /// The agent's OBO got a grant error; Entra's error code.
    AgentRefused(String),
    Down(String),
}

fn audit(purpose: Purpose, o: Option<&Owner>, decision: &str, detail: &str) {
    let (person, session, agent) = match o {
        Some(o) => (o.creator.as_str(), o.session.as_str(), o.agent.as_str()),
        None => ("-", "-", "-"),
    };
    let detail = if detail.is_empty() { String::new() } else { format!(" detail={}", detail.escape_default()) };
    let p = purpose.name();
    log::info!("audit purpose={p} person={person} session={session} agent={agent} decision={decision}{detail}");
}

async fn check<S: LinkStore>(State((b, purpose)): State<(Arc<Broker<S>>, Purpose)>, headers: HeaderMap) -> Response {
    let Some(actor) = bearer(&headers) else {
        audit(purpose, None, "deny-no-actor", "");
        return error_json(StatusCode::UNAUTHORIZED, NO_ACTOR);
    };
    let owner = match b.resolve(actor).await {
        Ok(o) => o,
        Err(e @ (IdentityError::NoActor | IdentityError::Rejected(_))) => {
            audit(purpose, None, "deny-no-actor", &e.to_string());
            return error_json(StatusCode::UNAUTHORIZED, NO_ACTOR);
        }
        Err(IdentityError::NotAPerson(m)) => {
            audit(purpose, None, "deny-not-a-person", &m);
            return error_json(
                StatusCode::FORBIDDEN,
                &format!(
                    "{m}: Microsoft 365 is used only for a person signed in to Botabot, in a session they started"
                ),
            );
        }
        Err(IdentityError::Unreachable(m)) => {
            audit(purpose, None, "error-kagent", &m);
            return error_json(
                StatusCode::BAD_GATEWAY,
                "the Microsoft 365 broker couldn't reach kagent: try again shortly",
            );
        }
    };
    // An ember acts as its own agent user, never on a person's link: refused before anything else.
    if let OwnerKind::Ember(name) = &owner.kind {
        audit(purpose, Some(&owner), "deny-ember", name);
        return error_json(StatusCode::FORBIDDEN, &format!("embers can't use {}", purpose.name()));
    }
    // Checked before any token is minted: only the purpose's callers (for mail, the agents with
    // no way to send data out) get a token, whoever's session it is.
    if !purpose.callers(b.config()).contains(&owner.agent) {
        audit(purpose, Some(&owner), "deny-agent", "");
        return error_json(StatusCode::FORBIDDEN, &format!("{} may not use {}", owner.agent, purpose.name()));
    }
    let token = match token_for(&b, &owner, purpose).await {
        Ok(t) => t,
        Err(Denied::Unlinked) => {
            audit(purpose, Some(&owner), "deny-unlinked", "");
            return error_json(StatusCode::FORBIDDEN, UNLINKED);
        }
        Err(Denied::Expired(code)) => {
            audit(purpose, Some(&owner), "deny-expired", &code);
            return error_json(StatusCode::FORBIDDEN, EXPIRED);
        }
        Err(Denied::AgentRefused(code)) => {
            audit(purpose, Some(&owner), "deny-agent-refused", &code);
            return error_json(StatusCode::FORBIDDEN, AGENT_REFUSED);
        }
        Err(Denied::NotSetUp) => {
            audit(purpose, Some(&owner), "deny-not-set-up", "");
            return error_json(StatusCode::FORBIDDEN, NOT_SET_UP);
        }
        Err(Denied::Down(m)) => {
            audit(purpose, Some(&owner), "error-upstream", &m);
            return error_json(
                StatusCode::BAD_GATEWAY,
                "the Microsoft 365 broker couldn't get a token: try again shortly",
            );
        }
    };
    let Ok(mut auth) = HeaderValue::from_str(&format!("Bearer {}", token.expose_secret())) else {
        audit(purpose, Some(&owner), "error-token", "Entra's token is not a valid header value");
        return error_json(StatusCode::BAD_GATEWAY, "the Microsoft 365 broker got an unusable token from Entra");
    };
    auth.set_sensitive(true);
    let mut resp = StatusCode::OK.into_response();
    resp.headers_mut().insert(axum::http::header::AUTHORIZATION, auth);
    if purpose == Purpose::Delegate {
        let (Ok(caller), Ok(session)) = (HeaderValue::from_str(&owner.agent), HeaderValue::from_str(&owner.session))
        else {
            audit(purpose, Some(&owner), "error-session", "the agent or session name is not a valid header value");
            return error_json(StatusCode::BAD_GATEWAY, "the Microsoft 365 broker got an unusable session from kagent");
        };
        resp.headers_mut().insert("x-botabot-caller", caller);
        resp.headers_mut().insert("x-botabot-session", session);
    }
    audit(purpose, Some(&owner), "allow", "");
    resp
}

/// The agent token for `owner`'s session: the person's token (cached, or refreshed once however
/// many calls are waiting), then the Agent ID exchange for the session's agent and `purpose`.
///
/// Runs in its own task: if the caller gives up (the gateway's ext_authz timeout drops this
/// request), a refresh already sent to Entra still finishes and saves the rotated refresh token.
async fn token_for<S: LinkStore>(b: &Arc<Broker<S>>, owner: &Owner, purpose: Purpose) -> Result<Secret, Denied> {
    let (b, oid, agent) = (b.clone(), owner.creator.clone(), owner.agent.clone());
    tokio::spawn(async move {
        let person = person_token(&b, &oid).await?;
        b.agent_token(&agent, &person, purpose).await.map_err(|e| match e {
            TokenError::NotSetUp(_) => Denied::NotSetUp,
            TokenError::Grant(code) | TokenError::Consent(code) => Denied::AgentRefused(code),
            TokenError::Refused(code) => Denied::Down(format!("Entra refused the agent token: {code}")),
            TokenError::Unreachable(m) if m.starts_with("credential: ") => Denied::Down(m),
            TokenError::Unreachable(m) => Denied::Down(format!("Entra: {m}")),
        })
    })
    .await
    .unwrap_or_else(|e| Err(Denied::Down(format!("token task failed: {e}"))))
}

/// "Botabot approvals"' token for `oid` ([`Broker::approvals_token`]), from `oid`'s own link,
/// as [`token_for`] gets an agent's: in its own task, so a refresh already sent still saves.
pub(crate) async fn approvals_token_for<S: LinkStore>(b: &Arc<Broker<S>>, oid: &str) -> Result<Secret, Denied> {
    let (b, oid) = (b.clone(), oid.to_string());
    tokio::spawn(async move {
        let person = person_token(&b, &oid).await?;
        b.approvals_token(&person).await.map_err(|e| match e {
            TokenError::NotSetUp(_) => Denied::NotSetUp,
            TokenError::Grant(code) | TokenError::Consent(code) => Denied::AgentRefused(code),
            TokenError::Refused(code) => Denied::Down(format!("Entra refused the approvals token: {code}")),
            TokenError::Unreachable(m) if m.starts_with("credential: ") => Denied::Down(m),
            TokenError::Unreachable(m) => Denied::Down(format!("Entra: {m}")),
        })
    })
    .await
    .unwrap_or_else(|e| Err(Denied::Down(format!("token task failed: {e}"))))
}

/// The person's current token for the blueprint, from their own link only. The token Entra
/// returns must name `oid`, and the oid it names travels with it ([`PersonToken`]), so one
/// person's token never reaches another's session.
pub(crate) async fn person_token<S: LinkStore>(b: &Broker<S>, oid: &str) -> Result<PersonToken, Denied> {
    let slot = b.slot(oid);
    let mut cached = slot.lock().await;
    if let Some(c) = cached.as_ref()
        && Instant::now() < c.until
        && c.person.oid == oid
    {
        return Ok(c.person.clone());
    }
    *cached = None;
    let link = b.store().get(oid).await.map_err(|e| Denied::Down(format!("store: {e:#}")))?.ok_or(Denied::Unlinked)?;
    if link.oid != oid {
        return Err(Denied::Down("the stored link belongs to someone else".into()));
    }
    let scope = format!("{} offline_access", b.config().blueprint_scope());
    let reply = b
        .link_token_request(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", link.refresh_token.expose_secret()),
            ("scope", &scope),
        ])
        .await
        .map_err(|e| match e {
            TokenError::Grant(code) | TokenError::Consent(code) => {
                log::info!("the Microsoft 365 link for {oid} no longer works: Entra said {code}");
                Denied::Expired(code)
            }
            TokenError::NotSetUp(m) | TokenError::Refused(m) => Denied::Down(format!("Entra refused the refresh: {m}")),
            TokenError::Unreachable(m) if m.starts_with("credential: ") => Denied::Down(m),
            TokenError::Unreachable(m) => Denied::Down(format!("Entra: {m}")),
        })?;
    // Entra rotates the refresh token (and may stop honouring the old one): save the new one
    // first, before the slot is released and whatever the access token turns out to be. It
    // continues the grant stored under this oid, so it belongs here even if the access token
    // can't be verified right now (say, the tenant's keys are mid-rotation).
    if let Some(rt) = &reply.refresh_token
        && *rt != link.refresh_token
    {
        let rotated = Link { refresh_token: rt.clone(), ..link.clone() };
        if let Err(e) = b.store().put(&rotated).await {
            log::warn!("saving {oid}'s rotated refresh token failed (the old one is kept): {e:#}");
        }
    }
    let claims = b
        .verify_person_token(reply.access_token.expose_secret())
        .await
        .map_err(|e| Denied::Down(format!("Entra's token didn't verify: {e}")))?;
    if claims.oid != oid {
        log::error!("Entra returned a token for {} when refreshing {oid}'s link: refused", claims.oid);
        return Err(Denied::Down("Entra's token names someone else".into()));
    }
    let person = PersonToken { oid: claims.oid, token: reply.access_token };
    *cached = Some(Cached {
        person: person.clone(),
        until: Instant::now() + reply.expires_in.saturating_sub(Duration::from_secs(300)),
    });
    Ok(person)
}
