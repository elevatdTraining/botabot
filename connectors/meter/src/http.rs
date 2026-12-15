//! meter's HTTP API.
//!
//! Public port (`:8080`, reached only through the `kagent` gateway), owner-checked with the
//! caller's own token ([`crate::owner`]); a conversation the caller doesn't own is answered exactly
//! like one that doesn't exist, `404 {"error":"not found"}`:
//! - `GET /usage/{ctx}` → [`crate::Summary`], counting only descendants kagent also shows the caller
//! - `GET /conversation-meta/{ctx}` → [`crate::Meta`]; `PUT` a [`crate::MetaUpdate`] (the fields
//!   it names are set, the rest kept) → 204
//! - `GET /conversation-meta?ids=a,b,…` (at most [`MAX_META_IDS`]) → `{"<id>": Meta, …}` for the
//!   ids kagent shows the caller; any other id (someone else's, unknown, not an id) is simply
//!   absent, so the answer says no more than one 404 per id would. One gateway request for the
//!   app's startup star load, instead of one per conversation.
//!
//! Internal port (`:9102`, only delegate-mcp and namer may reach it), each path with its own
//! bearer token:
//! - `POST /internal/child` (`METER_CHILD_TOKEN`, plus the person's own `Authorization` value in
//!   `x-person-authorization`): `{"parent","child","agent":"namespace/name"}` → 204; 403 unless
//!   kagent shows both conversations to that person
//! - `POST /internal/unlinked` (`METER_CHILD_TOKEN` and `x-person-authorization`, as above):
//!   `{"parent","agent"}` → 204; delegate-mcp's last word on a child link it couldn't make: the
//!   parent's usage is shown `partial` from then on. 403 unless kagent shows the parent to the
//!   person
//! - `POST /internal/naming` (`METER_NAMING_TOKEN`): `{"context","model","input","output",
//!   "cache_read"?,"cache_write"?}` → 204
//!
//! Every request logs one line: route, status and the context id (never a token or any text).

use std::collections::HashSet;
use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use connector_core::secret::Secret;
use serde::Deserialize;
use serde_json::json;

use crate::owner::{Kagent, Session};
use crate::{MetaUpdate, Prices, Store, UsageRecord, is_agent_name, is_id, is_model_name, naming_session};

/// The most delegated descendants checked with kagent for one `/usage`. Descendants past it are
/// left out and the summary is marked `partial`.
pub const MAX_CHILD_CHECKS: usize = 64;

/// The most ids one `GET /conversation-meta?ids=` takes (each costs meter a kagent lookup).
pub const MAX_META_IDS: usize = 50;

/// kagent calls in flight at once for one `/usage` or one `GET /conversation-meta?ids=`.
const CHECKS_IN_FLIGHT: usize = 8;

/// The header delegate-mcp forwards the person's own `Authorization` value in, on
/// `/internal/child`.
pub const PERSON_AUTHORIZATION: &str = "x-person-authorization";

/// Shared state of both routers. Cheap to clone.
#[derive(Clone)]
pub struct App {
    store: Arc<Store>,
    prices: Arc<Prices>,
    kagent: Kagent,
    child_token: Arc<Secret>,
    naming_token: Arc<Secret>,
}

impl App {
    pub fn new(
        store: Arc<Store>,
        prices: Arc<Prices>,
        kagent: Kagent,
        child_token: Secret,
        naming_token: Secret,
    ) -> App {
        App { store, prices, kagent, child_token: Arc::new(child_token), naming_token: Arc::new(naming_token) }
    }
}

fn error(status: StatusCode, msg: &str) -> Response {
    (status, axum::Json(json!({ "error": msg }))).into_response()
}

fn not_found() -> Response {
    error(StatusCode::NOT_FOUND, "not found")
}

/// Logs the request's one line and passes the response on.
fn done(route: &str, ctx: &str, resp: Response) -> Response {
    log::info!("request route={route} status={} context={ctx}", resp.status().as_u16());
    resp
}

/// Whether a header value is `Bearer <non-empty token>`.
fn is_bearer(v: &HeaderValue) -> bool {
    v.to_str()
        .ok()
        .and_then(|v| v.trim().split_once(' '))
        .is_some_and(|(scheme, token)| scheme.eq_ignore_ascii_case("bearer") && !token.trim().is_empty())
}

/// The `Authorization` header when it is a non-empty bearer token.
fn bearer_header(headers: &HeaderMap) -> Option<&HeaderValue> {
    headers.get(header::AUTHORIZATION).filter(|v| is_bearer(v))
}

/// Compares in time independent of where the first difference is.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn token_ok(headers: &HeaderMap, want: &Secret) -> bool {
    let Some(v) = bearer_header(headers).and_then(|v| v.to_str().ok()) else { return false };
    let token = v.trim().split_once(' ').map(|(_, t)| t.trim()).unwrap_or("");
    !want.is_empty() && same(token.as_bytes(), want.expose_secret().as_bytes())
}

/// Runs blocking store work off the async threads.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> anyhow::Result<T> + Send + 'static) -> anyhow::Result<T> {
    tokio::task::spawn_blocking(f).await.map_err(|e| anyhow::anyhow!("store task failed: {e}"))?
}

fn store_failed(e: anyhow::Error) -> Response {
    log::error!("store: {e:#}");
    error(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
}

/// Why a public request was refused.
enum Refused {
    /// No bearer token.
    Unauthorized,
    /// Not an id, or not the caller's (the context id when it is one, for the log).
    NotFound(Option<String>),
}

impl Refused {
    fn respond(self, route: &str) -> Response {
        match self {
            Refused::Unauthorized => done(route, "-", error(StatusCode::UNAUTHORIZED, "unauthorized")),
            Refused::NotFound(ctx) => done(route, ctx.as_deref().unwrap_or("-"), not_found()),
        }
    }
}

/// The owner check every public route starts with: the lowercased context and kagent's view of
/// it.
async fn owned(app: &App, headers: &HeaderMap, raw: &str) -> Result<(String, Session), Refused> {
    let auth = bearer_header(headers).ok_or(Refused::Unauthorized)?;
    let ctx = raw.to_ascii_lowercase();
    if !is_id(&ctx) {
        return Err(Refused::NotFound(None));
    }
    match app.kagent.session(auth, &ctx).await {
        Some(s) => Ok((ctx, s)),
        None => Err(Refused::NotFound(Some(ctx))),
    }
}

async fn usage(State(app): State<App>, headers: HeaderMap, Path(raw): Path<String>) -> Response {
    const ROUTE: &str = "/usage";
    let (ctx, session) = match owned(&app, &headers, &raw).await {
        Ok(o) => o,
        Err(r) => return r.respond(ROUTE),
    };
    let Some(auth) = bearer_header(&headers).cloned() else { return done(ROUTE, &ctx, not_found()) };

    // Every descendant the store links to `ctx` counts only if kagent shows it to the caller too
    // (a link can't make someone else's usage visible), and gives its activity times.
    let (store, c) = (app.store.clone(), ctx.clone());
    let descendants = match blocking(move || store.descendants(&c)).await {
        Ok(d) => d.into_iter().map(|(c, _)| c).collect::<Vec<_>>(),
        Err(e) => return done(ROUTE, &ctx, store_failed(e)),
    };
    let capped = descendants.len() > MAX_CHILD_CHECKS;
    let mut activity: Vec<i64> = [session.created_at, session.updated_at].into_iter().flatten().collect();
    let mut owned_children = HashSet::new();
    let slots = Arc::new(tokio::sync::Semaphore::new(CHECKS_IN_FLIGHT));
    let mut lookups = tokio::task::JoinSet::new();
    for child in descendants.into_iter().take(MAX_CHILD_CHECKS) {
        let (kagent, auth, slots) = (app.kagent.clone(), auth.clone(), slots.clone());
        lookups.spawn(async move {
            let _slot = slots.acquire_owned().await.ok()?;
            kagent.session(&auth, &child).await
        });
    }
    while let Some(found) = lookups.join_next().await {
        if let Ok(Some(s)) = found {
            activity.extend([s.created_at, s.updated_at].into_iter().flatten());
            owned_children.insert(s.id);
        }
    }

    let (store, prices, c) = (app.store.clone(), app.prices.clone(), ctx.clone());
    let summary = blocking(move || store.summary_of(&c, &prices, &activity, &|d| owned_children.contains(d)));
    let resp = match summary.await {
        Ok(mut s) => {
            // Unchecked descendants are left out, so the total isn't complete.
            s.partial |= capped;
            axum::Json(s).into_response()
        }
        Err(e) => store_failed(e),
    };
    done(ROUTE, &ctx, resp)
}

async fn get_meta(State(app): State<App>, headers: HeaderMap, Path(raw): Path<String>) -> Response {
    const ROUTE: &str = "GET /conversation-meta";
    let ctx = match owned(&app, &headers, &raw).await {
        Ok((c, _)) => c,
        Err(r) => return r.respond(ROUTE),
    };
    let (store, c) = (app.store.clone(), ctx.clone());
    let resp = match blocking(move || store.meta(&c)).await {
        Ok(m) => axum::Json(m).into_response(),
        Err(e) => store_failed(e),
    };
    done(ROUTE, &ctx, resp)
}

async fn put_meta(State(app): State<App>, headers: HeaderMap, Path(raw): Path<String>, body: Bytes) -> Response {
    const ROUTE: &str = "PUT /conversation-meta";
    let ctx = match owned(&app, &headers, &raw).await {
        Ok((c, _)) => c,
        Err(r) => return r.respond(ROUTE),
    };
    let Ok(update) = serde_json::from_slice::<MetaUpdate>(&body) else {
        return done(
            ROUTE,
            &ctx,
            error(
                StatusCode::BAD_REQUEST,
                "expected any of {\"manual_name\": bool, \"named_turns\": 0..255, \"starred\": bool}",
            ),
        );
    };
    let (store, c) = (app.store.clone(), ctx.clone());
    let resp = match blocking(move || store.update_meta(&c, &update)).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => store_failed(e),
    };
    done(ROUTE, &ctx, resp)
}

/// `GET /conversation-meta?ids=a,b,…`: the state of each id kagent shows the caller.
async fn get_metas(
    State(app): State<App>,
    headers: HeaderMap,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    const ROUTE: &str = "GET /conversation-meta?ids";
    let Some(auth) = bearer_header(&headers).cloned() else {
        return Refused::Unauthorized.respond(ROUTE);
    };
    let Some(raw) = query.get("ids") else {
        return done(ROUTE, "-", error(StatusCode::BAD_REQUEST, "expected ?ids=<id>,<id>,…"));
    };
    let mut ids: Vec<String> = Vec::new();
    for id in raw.split(',').map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty()) {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    if ids.len() > MAX_META_IDS {
        return done(ROUTE, "-", error(StatusCode::BAD_REQUEST, "too many ids"));
    }
    // Not an id: absent, as an unknown one is (and never sent to kagent).
    ids.retain(|id| is_id(id));
    let slots = Arc::new(tokio::sync::Semaphore::new(CHECKS_IN_FLIGHT));
    let mut lookups = tokio::task::JoinSet::new();
    for id in ids {
        let (kagent, auth, slots) = (app.kagent.clone(), auth.clone(), slots.clone());
        lookups.spawn(async move {
            let _slot = slots.acquire_owned().await.ok()?;
            kagent.owns(&auth, &id).await.then_some(id)
        });
    }
    let mut owned = Vec::new();
    while let Some(found) = lookups.join_next().await {
        if let Ok(Some(id)) = found {
            owned.push(id);
        }
    }
    let n = owned.len();
    let store = app.store.clone();
    let resp = match blocking(move || store.metas(&owned)).await {
        Ok(metas) => axum::Json(metas.into_iter().map(|(id, m)| (id, json!(m))).collect::<serde_json::Map<_, _>>())
            .into_response(),
        Err(e) => store_failed(e),
    };
    log::info!("request route={ROUTE} status={} owned={n}", resp.status().as_u16());
    resp
}

/// The routes of the public port.
pub fn public_router(app: App) -> Router {
    Router::new()
        .route("/usage/{ctx}", get(usage))
        .route("/conversation-meta", get(get_metas))
        .route("/conversation-meta/{ctx}", get(get_meta).put(put_meta))
        .route("/healthz", get(|| async { StatusCode::NO_CONTENT }))
        .with_state(app)
}

#[derive(Deserialize)]
struct ChildBody {
    parent: String,
    child: String,
    agent: String,
}

/// `namespace/name`.
fn namespaced_agent(a: &str) -> bool {
    is_agent_name(a)
        && a.split_once('/').is_some_and(|(ns, name)| !ns.is_empty() && !name.is_empty() && !name.contains('/'))
}

async fn child(State(app): State<App>, headers: HeaderMap, body: Bytes) -> Response {
    const ROUTE: &str = "/internal/child";
    if !token_ok(&headers, &app.child_token) {
        return done(ROUTE, "-", error(StatusCode::UNAUTHORIZED, "unauthorized"));
    }
    let link = serde_json::from_slice::<ChildBody>(&body).ok().and_then(|b| {
        let (parent, child) = (b.parent.to_ascii_lowercase(), b.child.to_ascii_lowercase());
        (is_id(&parent) && is_id(&child) && parent != child && namespaced_agent(&b.agent))
            .then_some((parent, child, b.agent))
    });
    let Some((parent, child, agent)) = link else {
        return done(
            ROUTE,
            "-",
            error(
                StatusCode::BAD_REQUEST,
                "expected {\"parent\": \"<ctx>\", \"child\": \"<another ctx>\", \"agent\": \"<namespace/name>\"}",
            ),
        );
    };
    // Both conversations must be the person's: checked with their own token, which delegate-mcp
    // forwards for this call only (never stored or logged here).
    let Some(person) = headers.get(PERSON_AUTHORIZATION).filter(|v| is_bearer(v)) else {
        return done(ROUTE, &parent, error(StatusCode::UNAUTHORIZED, "the person's authorization is missing"));
    };
    let (p_owned, c_owned) = tokio::join!(app.kagent.owns(person, &parent), app.kagent.owns(person, &child));
    if !(p_owned && c_owned) {
        log::warn!(
            "link refused parent={parent} child={child}: not both the person's (parent={p_owned} child={c_owned})"
        );
        return done(ROUTE, &parent, error(StatusCode::FORBIDDEN, "not the person's conversations"));
    }
    let store = app.store.clone();
    let (p, c, a) = (parent.clone(), child.clone(), agent.clone());
    let resp = match blocking(move || store.link_child(&p, &c, &a)).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        // A cycle (or a store failure): refused, so delegate-mcp logs it and goes on.
        Err(e) => {
            log::warn!("link refused parent={parent} child={child}: {e:#}");
            error(StatusCode::CONFLICT, "link refused")
        }
    };
    log::info!("request route={ROUTE} status={} context={parent} child={child} agent={agent}", resp.status().as_u16());
    resp
}

#[derive(Deserialize)]
struct UnlinkedBody {
    parent: String,
    agent: String,
}

async fn unlinked(State(app): State<App>, headers: HeaderMap, body: Bytes) -> Response {
    const ROUTE: &str = "/internal/unlinked";
    if !token_ok(&headers, &app.child_token) {
        return done(ROUTE, "-", error(StatusCode::UNAUTHORIZED, "unauthorized"));
    }
    let parsed = serde_json::from_slice::<UnlinkedBody>(&body).ok().and_then(|b| {
        let parent = b.parent.to_ascii_lowercase();
        (is_id(&parent) && namespaced_agent(&b.agent)).then_some((parent, b.agent))
    });
    let Some((parent, agent)) = parsed else {
        return done(
            ROUTE,
            "-",
            error(StatusCode::BAD_REQUEST, "expected {\"parent\": \"<ctx>\", \"agent\": \"<namespace/name>\"}"),
        );
    };
    let Some(person) = headers.get(PERSON_AUTHORIZATION).filter(|v| is_bearer(v)) else {
        return done(ROUTE, &parent, error(StatusCode::UNAUTHORIZED, "the person's authorization is missing"));
    };
    if !app.kagent.owns(person, &parent).await {
        log::warn!("unlinked mark refused parent={parent}: not the person's");
        return done(ROUTE, &parent, error(StatusCode::FORBIDDEN, "not the person's conversation"));
    }
    let store = app.store.clone();
    let p = parent.clone();
    let resp = match blocking(move || store.mark_unlinked(&p)).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => store_failed(e),
    };
    log::info!("request route={ROUTE} status={} context={parent} agent={agent}", resp.status().as_u16());
    resp
}

#[derive(Deserialize)]
struct NamingBody {
    context: String,
    model: String,
    input: u64,
    output: u64,
    #[serde(default)]
    cache_read: u64,
    #[serde(default)]
    cache_write: u64,
    // A `response_id` in the report is ignored: an id already stored for a conversation's own
    // record must not let a naming report touch that record.
}

async fn naming(State(app): State<App>, headers: HeaderMap, body: Bytes) -> Response {
    const ROUTE: &str = "/internal/naming";
    if !token_ok(&headers, &app.naming_token) {
        return done(ROUTE, "-", error(StatusCode::UNAUTHORIZED, "unauthorized"));
    }
    let parsed = serde_json::from_slice::<NamingBody>(&body)
        .ok()
        .map(|b| (b.context.to_ascii_lowercase(), b))
        .filter(|(ctx, _)| is_id(ctx));
    let Some((ctx, b)) = parsed else {
        return done(
            ROUTE,
            "-",
            error(
                StatusCode::BAD_REQUEST,
                "expected {\"context\": \"<ctx>\", \"model\": \"<model>\", \"input\": n, \"output\": n}",
            ),
        );
    };
    let record = UsageRecord {
        session: naming_session(&ctx),
        model: if is_model_name(&b.model) { b.model } else { "unknown".into() },
        input: b.input,
        output: b.output,
        cache_read: b.cache_read,
        cache_write: b.cache_write,
        at: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0),
        response_id: None,
        partial: false,
    };
    let store = app.store.clone();
    let resp = match blocking(move || store.record(&record)).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => {
            log::warn!("naming usage refused context={ctx}: {e:#}");
            error(StatusCode::BAD_REQUEST, "usage refused")
        }
    };
    done(ROUTE, &ctx, resp)
}

/// The routes of the internal port.
pub fn internal_router(app: App) -> Router {
    Router::new()
        .route("/internal/child", post(child))
        .route("/internal/unlinked", post(unlinked))
        .route("/internal/naming", post(naming))
        .route("/healthz", get(|| async { StatusCode::NO_CONTENT }))
        .with_state(app)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_names_are_namespaced() {
        assert!(namespaced_agent("kagent/mail"));
        assert!(namespaced_agent("kagent/coder"));
        assert!(!namespaced_agent("mail"));
        assert!(!namespaced_agent("/mail"));
        assert!(!namespaced_agent("kagent/"));
        assert!(!namespaced_agent("a/b/c"));
    }

    #[test]
    fn token_compare() {
        let mut h = HeaderMap::new();
        let want = Secret::new("s3cret".into());
        assert!(!token_ok(&h, &want));
        h.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer s3cret"));
        assert!(token_ok(&h, &want));
        h.insert(header::AUTHORIZATION, HeaderValue::from_static("bearer  s3cret "));
        assert!(token_ok(&h, &want));
        h.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer s3cre"));
        assert!(!token_ok(&h, &want));
        h.insert(header::AUTHORIZATION, HeaderValue::from_static("Basic s3cret"));
        assert!(!token_ok(&h, &want));
        assert!(!token_ok(&h, &Secret::new(String::new())));
    }
}
