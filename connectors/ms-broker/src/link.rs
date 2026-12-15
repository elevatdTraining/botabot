//! Connecting a person's Microsoft 365, once: `/link/m365` (start), `/link/m365/callback`,
//! `/link/m365/status`, `/link/m365/unlink` on `:8080`, reached only through the `kagent`
//! gateway. The `/mail/link`, `/mail/callback`, `/mail/status` and `/mail/unlink` paths from
//! before stay as aliases.
//!
//! Starting (Botabot sign-in with `Botabot.User` required) returns an Entra authorize URL for the
//! link app (`LINK_APP_ID`) with scope `api://<blueprint>/access_as_user offline_access openid`, a
//! fresh `state` and a PKCE challenge, remembered for 10 minutes and bound to the caller's oid. The
//! blueprint itself can't be an authorization-code client (AADSTS82018), so the link app is.
//! Entra sends the browser to the callback, which carries no Entra token (a browser redirect
//! can't), so it trusts only that single-use state. It redeems the code as the link app (its
//! credential: the managed identity's token) with the PKCE verifier, verifies the token it gets
//! (audience: the blueprint), and stores the refresh token only if the account that signed in is
//! the account that started the link.
//!
//! D1's confirmations are here too: `GET /link/taint/pending` lists the caller's calls held for
//! confirmation, `POST /link/taint/confirm {id, allow}` settles one of them (see [`crate::taint`]).
//! D2's batches show there too (an entry per call, each naming its `batch`); `{batch, allow}`
//! answers every call in one and returns `{"waiting": bool}`: whether the assistant's
//! `request_approval` call was waiting and so got the answer (then the app sends no message).

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::store::{Link, LinkStore};
use crate::{Broker, Cached, Pending, PersonToken, USER_ROLE, bearer, error_json};

/// The person-facing routes (`:8080`).
pub fn link_router<S: LinkStore>(broker: Arc<Broker<S>>) -> Router {
    Router::new()
        .route("/link/m365", post(start::<S>))
        .route("/link/m365/callback", get(callback::<S>))
        .route("/link/m365/status", get(status::<S>))
        .route("/link/m365/unlink", post(unlink::<S>))
        .route("/mail/link", post(start::<S>))
        .route("/mail/callback", get(callback::<S>))
        .route("/mail/status", get(status::<S>))
        .route("/mail/unlink", post(unlink::<S>))
        .route("/link/taint/pending", get(taint_pending::<S>))
        .route("/link/taint/confirm", post(taint_confirm::<S>))
        .route("/healthz", get(|| async { StatusCode::NO_CONTENT }))
        .with_state(broker)
}

fn random(n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    getrandom::fill(&mut buf).expect("system randomness");
    buf
}

/// The caller's Botabot sign-in, verified again here (the gateway checked it too): the broker
/// holds people's refresh tokens, so it doesn't rely on one check. The token must come from one of
/// `PERSON_CLIENTS` (its `azp`, or `appid` in a v1 token): an agent identity's on-behalf-of token
/// carries the person's oid, the server API's audience and their role too, and is refused (403),
/// as is the blueprint's, whatever the setting says.
async fn person<S: LinkStore>(b: &Broker<S>, headers: &HeaderMap) -> Result<crate::Claims, Box<Response>> {
    let Some(token) = bearer(headers) else {
        return Err(Box::new(error_json(StatusCode::UNAUTHORIZED, "sign in to Botabot first")));
    };
    let claims =
        b.entra.verify(token, &b.config().entra_audience, USER_ROLE).await.map_err(|e| {
            Box::new(error_json(StatusCode::UNAUTHORIZED, &format!("your sign-in isn't valid here: {e}")))
        })?;
    let c = b.config();
    let client = claims.client.as_deref().unwrap_or("");
    let agent = client == c.agent_ids.blueprint || c.agent_ids.map.values().any(|a| a == client);
    if agent || !c.person_clients.iter().any(|p| p == client) {
        log::info!(
            "audit person={} client={} decision=deny-not-the-person",
            claims.oid,
            if client.is_empty() { "-".to_string() } else { client.escape_default().to_string() }
        );
        return Err(Box::new(error_json(
            StatusCode::FORBIDDEN,
            "only your own Botabot sign-in can do this, not an agent's token",
        )));
    }
    Ok(claims)
}

async fn start<S: LinkStore>(State(b): State<Arc<Broker<S>>>, headers: HeaderMap) -> Response {
    let who = match person(&b, &headers).await {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let state = hex::encode(random(32));
    let verifier = URL_SAFE_NO_PAD.encode(random(32));
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let c = b.config();
    let mut url = url::Url::parse(&c.login_url("authorize")).expect("authorize URL");
    url.query_pairs_mut()
        .append_pair("client_id", &c.link_app_id)
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", &c.callback_url)
        .append_pair("scope", &format!("{} offline_access openid", c.blueprint_scope()))
        .append_pair("state", &state)
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("prompt", "select_account");
    {
        let mut pending = b.pending.lock().unwrap();
        let now = Instant::now();
        pending.retain(|_, p| p.until > now);
        pending.insert(state, Pending { oid: who.oid.clone(), verifier, until: now + c.link_ttl });
    }
    log::info!("audit person={} decision=link-started", who.oid);
    axum::Json(json!({ "url": url.as_str() })).into_response()
}

#[derive(Deserialize)]
struct CallbackQuery {
    #[serde(default)]
    code: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    error: String,
}

fn escape(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '&' => "&amp;".into(),
            '<' => "&lt;".into(),
            '>' => "&gt;".into(),
            '"' => "&quot;".into(),
            '\'' => "&#39;".into(),
            c => c.to_string(),
        })
        .collect()
}

/// A small HTML page for the browser tab. Never cached, and no Referer (the URL held the code).
fn page(status: StatusCode, title: &str, msg: &str) -> Response {
    let body = format!(
        "<!DOCTYPE html><meta charset=\"utf-8\"><title>{t}</title>\n\
         <body style=\"font:16px system-ui;margin:4em auto;max-width:32em;color:#222\"><h2>{t}</h2><p>{m}</p></body>\n",
        t = escape(title),
        m = escape(msg)
    );
    (
        status,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        body,
    )
        .into_response()
}

const NOT_CONNECTED: &str = "Microsoft 365 not connected";

async fn callback<S: LinkStore>(State(b): State<Arc<Broker<S>>>, Query(q): Query<CallbackQuery>) -> Response {
    // Single use: the state is removed whatever happens next.
    let p = if q.state.is_empty() { None } else { b.pending.lock().unwrap().remove(&q.state) };
    let Some(p) = p.filter(|p| Instant::now() < p.until) else {
        return page(
            StatusCode::BAD_REQUEST,
            "Link expired",
            "This link is no longer valid. Start again from Botabot (Connect Microsoft 365).",
        );
    };
    if !q.error.is_empty() || q.code.is_empty() {
        let why = if q.error.is_empty() { "no code".to_string() } else { q.error.chars().take(64).collect() };
        log::info!("audit person={} decision=link-declined reason={}", p.oid, why.escape_default());
        return page(
            StatusCode::BAD_REQUEST,
            NOT_CONNECTED,
            &format!("Nothing was linked ({why}). You can close this tab."),
        );
    }
    let c = b.config();
    let scope = format!("{} offline_access openid", c.blueprint_scope());
    let reply = match b
        .link_token_request(&[
            ("grant_type", "authorization_code"),
            ("code", &q.code),
            ("redirect_uri", &c.callback_url),
            ("code_verifier", &p.verifier),
            ("scope", &scope),
        ])
        .await
    {
        Ok(r) => r,
        Err(e) => {
            log::warn!("audit person={} decision=link-failed error={e:?}", p.oid);
            return page(
                StatusCode::BAD_GATEWAY,
                "Linking failed",
                "Entra didn't accept the sign-in. Start again from Botabot.",
            );
        }
    };
    let claims = match b.verify_person_token(reply.access_token.expose_secret()).await {
        Ok(cl) => cl,
        Err(e) => {
            log::warn!("audit person={} decision=link-refused error={e}", p.oid);
            return page(
                StatusCode::FORBIDDEN,
                NOT_CONNECTED,
                "Entra's answer wasn't a token for Botabot's agents. Nothing was linked. Start again from Botabot.",
            );
        }
    };
    // The account that signed in must be the one that asked: otherwise B's Microsoft 365 would be
    // linked to A's sessions. Nothing is stored.
    if claims.oid != p.oid {
        log::warn!("audit person={} decision=link-wrong-account signed_in_as={}", p.oid, claims.oid);
        return page(
            StatusCode::FORBIDDEN,
            NOT_CONNECTED,
            "You signed in as a different account than the one linking. Nothing was linked. Start again from Botabot and sign in as yourself.",
        );
    }
    let Some(refresh_token) = reply.refresh_token else {
        log::warn!("audit person={} decision=link-failed error=no-refresh-token", p.oid);
        return page(
            StatusCode::BAD_GATEWAY,
            "Linking failed",
            "Entra returned no refresh token. Start again from Botabot.",
        );
    };
    let upn = claims.upn.clone().unwrap_or_else(|| claims.oid.clone());
    let linked_at = time::OffsetDateTime::now_utc()
        .replace_nanosecond(0)
        .unwrap_or_else(|_| time::OffsetDateTime::now_utc())
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();
    let link = Link { oid: claims.oid.clone(), upn: upn.clone(), refresh_token, linked_at };
    // Under the person's slot, so a refresh in flight can't overwrite the new link.
    let slot = b.slot(&link.oid);
    let mut cached = slot.lock().await;
    if let Err(e) = b.store().put(&link).await {
        log::error!("audit person={} decision=link-failed error={e:#}", p.oid);
        return page(StatusCode::BAD_GATEWAY, "Linking failed", "The broker couldn't save the link. Try again.");
    }
    // The person's token from the redemption: the oid it was verified to name, and the token.
    *cached = Some(Cached {
        person: PersonToken { oid: claims.oid, token: reply.access_token },
        until: Instant::now() + reply.expires_in.saturating_sub(Duration::from_secs(300)),
    });
    drop(cached);
    log::info!("audit person={} upn={upn} decision=linked", p.oid);
    page(StatusCode::OK, "Microsoft 365 connected", "Microsoft 365 connected. You can close this tab.")
}

async fn status<S: LinkStore>(State(b): State<Arc<Broker<S>>>, headers: HeaderMap) -> Response {
    let who = match person(&b, &headers).await {
        Ok(c) => c,
        Err(r) => return *r,
    };
    match b.store().get(&who.oid).await {
        Ok(Some(l)) => axum::Json(json!({ "linked": true, "upn": l.upn, "linked_at": l.linked_at })).into_response(),
        Ok(None) => axum::Json(json!({ "linked": false })).into_response(),
        Err(e) => {
            log::error!("reading the Microsoft 365 link for {}: {e:#}", who.oid);
            error_json(StatusCode::BAD_GATEWAY, "couldn't read your Microsoft 365 link")
        }
    }
}

async fn unlink<S: LinkStore>(State(b): State<Arc<Broker<S>>>, headers: HeaderMap) -> Response {
    let who = match person(&b, &headers).await {
        Ok(c) => c,
        Err(r) => return *r,
    };
    // Under the person's slot: a refresh in flight can't save its rotated token after this.
    let slot = b.slot(&who.oid);
    let mut cached = slot.lock().await;
    if let Err(e) = b.store().delete(&who.oid).await {
        log::error!("deleting the Microsoft 365 link for {}: {e:#}", who.oid);
        return error_json(StatusCode::BAD_GATEWAY, "couldn't remove your Microsoft 365 link");
    }
    *cached = None;
    drop(cached);
    log::info!("audit person={} decision=unlinked", who.oid);
    StatusCode::NO_CONTENT.into_response()
}

async fn taint_pending<S: LinkStore>(State(b): State<Arc<Broker<S>>>, headers: HeaderMap) -> Response {
    let who = match person(&b, &headers).await {
        Ok(c) => c,
        Err(r) => return *r,
    };
    axum::Json(b.taints.held_for(&who.oid, Instant::now())).into_response()
}

#[derive(Deserialize)]
struct ConfirmBody {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    batch: Option<String>,
    allow: bool,
}

async fn taint_confirm<S: LinkStore>(
    State(b): State<Arc<Broker<S>>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let who = match person(&b, &headers).await {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let req = match serde_json::from_slice::<ConfirmBody>(&body) {
        Ok(r) if r.id.is_some() != r.batch.is_some() => r,
        _ => {
            return error_json(
                StatusCode::BAD_REQUEST,
                "expected {\"id\" or \"batch\": \"...\", \"allow\": true|false}",
            );
        }
    };
    let decision = if req.allow { "confirmed" } else { "declined" };
    if let Some(batch) = &req.batch {
        // Someone else's batch is the same 404 as an unknown one.
        let Some((b, waiting)) = b.taints.answer(&who.oid, batch, req.allow, Instant::now()) else {
            return error_json(StatusCode::NOT_FOUND, "no such request waiting for your answer");
        };
        let tools: Vec<&str> = b.calls.iter().map(|c| c.tool.as_str()).collect();
        let decision = if req.allow { "approval-allowed" } else { "approval-denied" };
        log::info!(
            "audit session={} person={} tool={} batch={} calls={} waiting={waiting} decision={decision}",
            b.session,
            who.oid,
            tools.join(","),
            b.id,
            b.calls.len()
        );
        return axum::Json(json!({ "waiting": waiting })).into_response();
    }
    let id = req.id.unwrap_or_default();
    // Someone else's id is the same 404 as an unknown one.
    let held = match b.taints.confirm(&who.oid, &id, req.allow, Instant::now()) {
        Ok(h) => h,
        Err(crate::taint::Settle::NotFound) => {
            return error_json(StatusCode::NOT_FOUND, "no such call waiting for your confirmation");
        }
        Err(crate::taint::Settle::CannotAllow(why)) => {
            log::info!("audit person={} decision=allow-refused", who.oid);
            return error_json(StatusCode::CONFLICT, &format!("this call can only be denied: {why}"));
        }
    };
    log::info!(
        "audit session={} person={} tool={} decision={decision}",
        held.session,
        who.oid,
        crate::taint::log_name(&held.tool)
    );
    StatusCode::NO_CONTENT.into_response()
}
