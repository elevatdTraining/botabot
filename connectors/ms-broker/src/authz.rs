//! ext_authz for the `mail` gateway (`:8081`; any method and path).
//!
//! The gateway forwards only the request's `Authorization`, which Substrate's egress set to the
//! session's actor token. The broker finds whose session it is (kagent), takes that person's
//! link, and answers 200 with `x-user-assertion: <mail-app access token>`, which the gateway then
//! exchanges for a Graph `Mail.Read` token (OBO). Everything else is a denial the agent can act on:
//!
//! | case | answer |
//! |---|---|
//! | no actor token, or kagent doesn't accept it | 401 `no session identity on this request` |
//! | the session wasn't created by a signed-in person | 403 |
//! | the session's agent isn't one of the mail agents (`MAIL_AGENTS`) | 403 `agent <ns/name> may not read mail` |
//! | the person hasn't linked mail | 403 `the person hasn't linked mail yet: ...` |
//! | the link no longer works (`invalid_grant`) | 403 `your mail link has expired: ...` |
//! | kagent, Entra or the store can't be reached | 502 |
//!
//! Access tokens are cached per person until 5 minutes before they expire. A refresh happens
//! under that person's slot lock, so concurrent calls make one refresh, and the rotated refresh
//! token Entra returns is saved before anyone else can use the old one.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};

use connector_core::Secret;

use crate::identity::{IdentityError, Owner};
use crate::store::{Link, LinkStore};
use crate::{Broker, Cached, MAIL_ROLE, TokenError, bearer, error_json};

pub const NO_ACTOR: &str = "no session identity on this request";
pub const EXPIRED: &str = "your mail link has expired: link your mail again in Botabot";

/// The ext_authz listener's routes (`:8081`): every method and path.
pub fn authz_router<S: LinkStore>(broker: Arc<Broker<S>>) -> Router {
    Router::new().fallback(check::<S>).with_state(broker)
}

/// Why a request gets no token.
enum Denied {
    Unlinked,
    Expired,
    NoRole(String),
    Down(String),
}

fn audit(o: Option<&Owner>, decision: &str, detail: &str) {
    let (person, session, agent) = match o {
        Some(o) => (o.creator.as_str(), o.session.as_str(), o.agent.as_str()),
        None => ("-", "-", "-"),
    };
    let detail = if detail.is_empty() { String::new() } else { format!(" detail={}", detail.escape_default()) };
    log::info!("audit person={person} session={session} agent={agent} decision={decision}{detail}");
}

async fn check<S: LinkStore>(State(b): State<Arc<Broker<S>>>, headers: HeaderMap) -> Response {
    let Some(actor) = bearer(&headers) else {
        audit(None, "deny-no-actor", "");
        return error_json(StatusCode::UNAUTHORIZED, NO_ACTOR);
    };
    let owner = match b.identity.owner(actor).await {
        Ok(o) => o,
        Err(e @ (IdentityError::NoActor | IdentityError::Rejected(_))) => {
            audit(None, "deny-no-actor", &e.to_string());
            return error_json(StatusCode::UNAUTHORIZED, NO_ACTOR);
        }
        Err(IdentityError::NotAPerson(m)) => {
            audit(None, "deny-not-a-person", &m);
            return error_json(
                StatusCode::FORBIDDEN,
                &format!("{m}: mail is read only for a person signed in to Botabot, in a session they started"),
            );
        }
        Err(IdentityError::Unreachable(m)) => {
            audit(None, "error-kagent", &m);
            return error_json(StatusCode::BAD_GATEWAY, "the mail broker couldn't reach kagent: try again shortly");
        }
    };
    // Checked before any token is minted: only the mail agents, which have no way to send data
    // out, may read mail, whoever's session it is.
    if !b.config().mail_agents.contains(&owner.agent) {
        audit(Some(&owner), "deny-agent", "");
        return error_json(StatusCode::FORBIDDEN, &format!("agent {} may not read mail", owner.agent));
    }
    match token_for(&b, &owner.creator).await {
        Ok((token, _)) => {
            let Ok(mut value) = HeaderValue::from_str(token.expose_secret()) else {
                audit(Some(&owner), "error-token", "Entra's token is not a valid header value");
                return error_json(StatusCode::BAD_GATEWAY, "the mail broker got an unusable token from Entra");
            };
            value.set_sensitive(true);
            audit(Some(&owner), "allow", "");
            let mut resp = StatusCode::OK.into_response();
            resp.headers_mut().insert("x-user-assertion", value);
            resp
        }
        Err(Denied::Unlinked) => {
            audit(Some(&owner), "deny-unlinked", "");
            error_json(
                StatusCode::FORBIDDEN,
                "the person hasn't linked mail yet: ask them to choose Connect mail in Botabot (the card in this conversation, or Settings → Mail)",
            )
        }
        Err(Denied::Expired) => {
            audit(Some(&owner), "deny-expired", "");
            error_json(StatusCode::FORBIDDEN, EXPIRED)
        }
        Err(Denied::NoRole(who)) => {
            audit(Some(&owner), "deny-no-role", "");
            error_json(
                StatusCode::FORBIDDEN,
                &format!("{who} may no longer read mail through Botabot (no {MAIL_ROLE} role): ask an admin"),
            )
        }
        Err(Denied::Down(m)) => {
            audit(Some(&owner), "error-upstream", &m);
            error_json(StatusCode::BAD_GATEWAY, "the mail broker couldn't get a mail token: try again shortly")
        }
    }
}

/// The person's current access token for the mail app: cached, or refreshed (once, however many
/// calls are waiting). Only `oid`'s own link is ever read, and the token Entra returns must name
/// `oid`, so one person's token never reaches another's session.
///
/// Runs in its own task: if the caller gives up (the gateway's ext_authz timeout drops this
/// request), a refresh already sent to Entra still finishes and saves the rotated refresh token.
async fn token_for<S: LinkStore>(b: &Arc<Broker<S>>, oid: &str) -> Result<(Secret, String), Denied> {
    let (b, oid) = (b.clone(), oid.to_string());
    tokio::spawn(async move { cached_or_refreshed(&b, &oid).await })
        .await
        .unwrap_or_else(|e| Err(Denied::Down(format!("token task failed: {e}"))))
}

async fn cached_or_refreshed<S: LinkStore>(b: &Broker<S>, oid: &str) -> Result<(Secret, String), Denied> {
    let slot = b.slot(oid);
    let mut cached = slot.lock().await;
    if let Some(c) = cached.as_ref()
        && Instant::now() < c.until
    {
        return Ok((c.token.clone(), c.upn.clone()));
    }
    *cached = None;
    let link = b.store().get(oid).await.map_err(|e| Denied::Down(format!("store: {e:#}")))?.ok_or(Denied::Unlinked)?;
    let scope = format!("{} offline_access", b.config().mail_scope);
    let reply = b
        .token_request(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", link.refresh_token.expose_secret()),
            ("scope", &scope),
        ])
        .await
        .map_err(|e| match e {
            TokenError::Grant(code) => {
                log::info!("mail link for {oid} no longer works: Entra said {code}");
                Denied::Expired
            }
            TokenError::Refused(code) => Denied::Down(format!("Entra refused the refresh: {code}")),
            TokenError::Unreachable(m) => Denied::Down(format!("Entra: {m}")),
        })?;
    let claims = match b.entra.verify(reply.access_token.expose_secret(), &b.config().mail_client_id, MAIL_ROLE).await {
        Ok(c) => c,
        Err(e) if e.contains(MAIL_ROLE) => return Err(Denied::NoRole(link.upn.clone())),
        Err(e) => return Err(Denied::Down(format!("Entra's token didn't verify: {e}"))),
    };
    if claims.oid != oid {
        log::error!("Entra returned a token for {} when refreshing {oid}'s link: refused", claims.oid);
        return Err(Denied::Down("Entra's token names someone else".into()));
    }
    // Entra may rotate the refresh token (and may stop honouring the old one): save the new one
    // before releasing the slot.
    if let Some(rt) = reply.refresh_token
        && rt != link.refresh_token
    {
        let rotated = Link { refresh_token: rt, ..link.clone() };
        if let Err(e) = b.store().put(&rotated).await {
            log::warn!("saving {oid}'s rotated refresh token failed (the old one is kept): {e:#}");
        }
    }
    let token = reply.access_token;
    *cached = Some(Cached {
        token: token.clone(),
        upn: link.upn.clone(),
        until: Instant::now() + reply.expires_in.saturating_sub(Duration::from_secs(300)),
    });
    Ok((token, link.upn))
}
