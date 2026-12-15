//! The meter service over HTTP: the public API (owner-checked through a mock kagent `/mcp`), the
//! internal reports, and OTLP ingestion.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::http::HeaderMap;
use axum::routing::post;
use meter::http::{App, internal_router, public_router};
use meter::ingest::otlp::{
    AnyValue, ExportLogsServiceRequest, KeyValue, LogRecord, ResourceLogs, ScopeLogs, any_value::Value as Av,
};
use meter::owner::Kagent;
use meter::{Meta, Prices, Store, UsageRecord};
use prost::Message as _;
use serde_json::{Value, json};

const OWNER: &str = "Bearer owner-token";
const CHILD_TOKEN: &str = "child-secret";
const NAMING_TOKEN: &str = "naming-secret";
const CTX: &str = "01a2aaaa-0000-7000-8000-000000000001";
const CHILD: &str = "01a2bbbb-0000-7000-8000-000000000002";

/// The sessions the mock kagent shows the owner: id → updated_at.
#[derive(Clone, Default)]
struct MockKagent {
    sessions: Arc<Mutex<HashMap<String, String>>>,
    /// The `Authorization` header of every call.
    seen_auth: Arc<Mutex<Vec<String>>>,
    /// Answer with this id instead of the one asked for.
    wrong_id: Arc<Mutex<bool>>,
}

async fn mock_mcp(
    axum::extract::State(m): axum::extract::State<MockKagent>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    m.seen_auth.lock().unwrap().push(auth.clone());
    assert_eq!(body["method"], "tools/call");
    assert_eq!(body["params"]["name"], "get_session");
    let id = body["params"]["arguments"]["session_id"].as_str().unwrap_or("").to_string();
    let updated = m.sessions.lock().unwrap().get(&id).cloned();
    match updated {
        Some(updated) if auth == OWNER => {
            let shown =
                if *m.wrong_id.lock().unwrap() { "01a2ffff-0000-7000-8000-00000000ffff".to_string() } else { id };
            Json(json!({"jsonrpc": "2.0", "id": 1, "result": {
                "content": [{"type": "text", "text": "…"}],
                "structuredContent": {"session": {"id": shown, "agent": "kagent/assistant", "state": "idle",
                    "created_at": updated, "updated_at": updated}, "total_turns": 1, "turns": []}}}))
        }
        _ => Json(json!({"jsonrpc": "2.0", "id": 1, "result": {
            "content": [{"type": "text", "text": "session not found"}], "isError": true}})),
    }
}

async fn spawn(router: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}")
}

struct Rig {
    public: String,
    internal: String,
    ingest: String,
    store: Arc<Store>,
    kagent: MockKagent,
    _dir: tempfile::TempDir,
}

fn rfc3339(unix: i64) -> String {
    time::OffsetDateTime::from_unix_timestamp(unix)
        .unwrap()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap()
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64
}

async fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&dir.path().join("meter.db")).unwrap());
    let kagent = MockKagent::default();
    kagent.sessions.lock().unwrap().insert(CTX.into(), rfc3339(now()));
    kagent.sessions.lock().unwrap().insert(CHILD.into(), rfc3339(now()));
    let kagent_url = spawn(axum::Router::new().route("/mcp", post(mock_mcp)).with_state(kagent.clone())).await;
    let prices = Prices::from_toml_str(
        "[models.\"claude-haiku-4-5\"]\ninput = 1.0\noutput = 5.0\ncache_read = 0.1\ncache_write = 1.25\n",
    )
    .unwrap();
    let app = App::new(
        store.clone(),
        Arc::new(prices),
        Kagent::new(&kagent_url).unwrap(),
        connector_core::secret::Secret::new(CHILD_TOKEN.into()),
        connector_core::secret::Secret::new(NAMING_TOKEN.into()),
    );
    let (ingest, rx) = meter::ingest::Ingest::channel(16);
    meter::ingest::spawn_worker(store.clone(), &ingest, rx);
    Rig {
        public: spawn(public_router(app.clone())).await,
        internal: spawn(internal_router(app)).await,
        ingest: spawn(meter::ingest::router(ingest)).await,
        store,
        kagent,
        _dir: dir,
    }
}

fn record(session: &str, id: &str, input: u64, output: u64) -> UsageRecord {
    UsageRecord {
        session: session.into(),
        model: "claude-haiku-4-5".into(),
        input,
        output,
        at: now(),
        response_id: Some(id.into()),
        ..UsageRecord::default()
    }
}

async fn get(url: &str, auth: Option<&str>) -> (u16, Value) {
    let mut req = reqwest::Client::new().get(url);
    if let Some(a) = auth {
        req = req.header("authorization", a);
    }
    let r = req.send().await.unwrap();
    let status = r.status().as_u16();
    (status, r.json().await.unwrap_or(Value::Null))
}

async fn post_json(url: &str, auth: Option<&str>, body: Value) -> u16 {
    post_as(url, auth, None, body).await
}

/// A child report: meter's token, and the person's own token forwarded by delegate-mcp.
async fn post_as(url: &str, auth: Option<&str>, person: Option<&str>, body: Value) -> u16 {
    let mut req = reqwest::Client::new().post(url).json(&body);
    if let Some(a) = auth {
        req = req.header("authorization", a);
    }
    if let Some(p) = person {
        req = req.header("x-person-authorization", p);
    }
    req.send().await.unwrap().status().as_u16()
}

#[tokio::test]
async fn usage_for_owner() {
    let r = rig().await;
    r.store.record(&record(CTX, "msg_1", 1211, 7)).unwrap();
    r.store.record(&record(CHILD, "msg_2", 100, 10)).unwrap();
    r.store.link_child(CTX, CHILD, "kagent/mail").unwrap();
    let (status, body) = get(&format!("{}/usage/{}", r.public, CTX.to_uppercase()), Some(OWNER)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["models"][0]["model"], "claude-haiku-4-5");
    assert_eq!(body["models"][0]["input"], 1211);
    assert_eq!(body["children"][0]["context"], CHILD);
    assert_eq!(body["children"][0]["agent"], "kagent/mail");
    assert_eq!(body["recorded"], true);
    assert_eq!(body["gaps"], false);
    // The caller's own token went to kagent, as is.
    assert!(r.kagent.seen_auth.lock().unwrap().iter().all(|a| a == OWNER));
}

#[tokio::test]
async fn foreign_context_is_not_found() {
    let r = rig().await;
    let other = "01a2cccc-0000-7000-8000-000000000003";
    r.store.record(&record(other, "msg_3", 5, 5)).unwrap();
    let not_found = json!({"error": "not found"});
    // kagent answers isError for a session the person can't see.
    let (status, body) = get(&format!("{}/usage/{other}", r.public), Some(OWNER)).await;
    assert_eq!((status, &body), (404, &not_found));
    // Someone else's token for the owner's conversation.
    let (status, body) = get(&format!("{}/usage/{CTX}", r.public), Some("Bearer someone-else")).await;
    assert_eq!((status, &body), (404, &not_found));
    // Not an id at all.
    let (status, body) = get(&format!("{}/usage/not%20an%20id", r.public), Some(OWNER)).await;
    assert_eq!((status, &body), (404, &not_found));
    // kagent answers for another session id.
    *r.kagent.wrong_id.lock().unwrap() = true;
    let (status, body) = get(&format!("{}/usage/{CTX}", r.public), Some(OWNER)).await;
    assert_eq!((status, &body), (404, &not_found));
    let (status, body) = get(&format!("{}/conversation-meta/{CTX}", r.public), Some(OWNER)).await;
    assert_eq!((status, &body), (404, &not_found));
}

#[tokio::test]
async fn kagent_unreachable_is_not_found() {
    let r = rig().await;
    let dir = tempfile::tempdir().unwrap();
    let app = App::new(
        Arc::new(Store::open(&dir.path().join("m.db")).unwrap()),
        Arc::new(Prices::default()),
        Kagent::new("http://127.0.0.1:1").unwrap(),
        connector_core::secret::Secret::new(CHILD_TOKEN.into()),
        connector_core::secret::Secret::new(NAMING_TOKEN.into()),
    );
    let public = spawn(public_router(app)).await;
    let (status, body) = get(&format!("{public}/usage/{CTX}"), Some(OWNER)).await;
    assert_eq!((status, body), (404, json!({"error": "not found"})));
    drop(r);
}

#[tokio::test]
async fn missing_auth_is_401() {
    let r = rig().await;
    for path in [format!("/usage/{CTX}"), format!("/conversation-meta/{CTX}")] {
        let (status, _) = get(&format!("{}{path}", r.public), None).await;
        assert_eq!(status, 401, "{path}");
        let (status, _) = get(&format!("{}{path}", r.public), Some("Basic abc")).await;
        assert_eq!(status, 401, "{path}");
    }
    assert!(r.kagent.seen_auth.lock().unwrap().is_empty(), "no kagent call without a token");
}

#[tokio::test]
async fn meta_put_then_get() {
    let r = rig().await;
    let url = format!("{}/conversation-meta/{CTX}", r.public);
    let (status, body) = get(&url, Some(OWNER)).await;
    assert_eq!((status, body), (200, json!({"manual_name": false, "named_turns": 0, "starred": false})));
    let put = reqwest::Client::new()
        .put(&url)
        .header("authorization", OWNER)
        .json(&json!({"manual_name": true, "named_turns": 1}))
        .send()
        .await
        .unwrap();
    assert_eq!(put.status().as_u16(), 204);
    let (status, body) = get(&url, Some(OWNER)).await;
    assert_eq!((status, body), (200, json!({"manual_name": true, "named_turns": 1, "starred": false})));
    assert_eq!(r.store.meta(CTX).unwrap(), Meta { manual_name: true, named_turns: 1, starred: false });
    // A body that isn't a Meta.
    let bad = reqwest::Client::new()
        .put(&url)
        .header("authorization", OWNER)
        .json(&json!({"manual_name": "yes"}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status().as_u16(), 400);
    // A stranger can't write it.
    let other = reqwest::Client::new()
        .put(&url)
        .header("authorization", "Bearer someone-else")
        .json(&json!({"manual_name": false, "named_turns": 0}))
        .send()
        .await
        .unwrap();
    assert_eq!(other.status().as_u16(), 404);
    assert_eq!(r.store.meta(CTX).unwrap(), Meta { manual_name: true, named_turns: 1, starred: false });
}

async fn put(url: &str, auth: &str, body: Value) -> (u16, Value) {
    let r = reqwest::Client::new().put(url).header("authorization", auth).json(&body).send().await.unwrap();
    let status = r.status().as_u16();
    (status, r.json().await.unwrap_or(Value::Null))
}

#[tokio::test]
async fn starred_round_trips_and_naming_writes_keep_it() {
    let r = rig().await;
    let url = format!("{}/conversation-meta/{CTX}", r.public);
    assert_eq!(put(&url, OWNER, json!({"starred": true})).await.0, 204);
    let (status, body) = get(&url, Some(OWNER)).await;
    assert_eq!((status, body), (200, json!({"manual_name": false, "named_turns": 0, "starred": true})));
    // A naming write from an app that doesn't know about stars leaves the star alone.
    assert_eq!(put(&url, OWNER, json!({"manual_name": true, "named_turns": 2})).await.0, 204);
    let (_, body) = get(&url, Some(OWNER)).await;
    assert_eq!(body, json!({"manual_name": true, "named_turns": 2, "starred": true}));
    // Unstarring leaves the naming state alone.
    assert_eq!(put(&url, OWNER, json!({"starred": false})).await.0, 204);
    let (_, body) = get(&url, Some(OWNER)).await;
    assert_eq!(body, json!({"manual_name": true, "named_turns": 2, "starred": false}));
    // A misspelt field is a 400, not a silent no-op.
    assert_eq!(put(&url, OWNER, json!({"stared": true})).await.0, 400);
}

#[tokio::test]
async fn starring_what_is_not_yours_is_not_found() {
    let r = rig().await;
    let not_found = (404, json!({"error": "not found"}));
    let random = "01a2dddd-0000-7000-8000-00000000dddd";
    assert_eq!(
        put(&format!("{}/conversation-meta/{random}", r.public), OWNER, json!({"starred": true})).await,
        not_found
    );
    let url = format!("{}/conversation-meta/{CTX}", r.public);
    assert_eq!(put(&url, "Bearer someone-else", json!({"starred": true})).await, not_found);
    assert_eq!(
        put(&format!("{}/conversation-meta/not%20an%20id", r.public), OWNER, json!({"starred": true})).await,
        not_found
    );
    assert_eq!(r.store.meta(CTX).unwrap(), Meta::default());
    assert_eq!(r.store.meta(random).unwrap(), Meta::default());
}

#[tokio::test]
async fn several_metas_at_once_only_the_callers() {
    let r = rig().await;
    let other = "01a2cccc-0000-7000-8000-000000000003";
    r.store.update_meta(CTX, &meter::MetaUpdate { starred: Some(true), ..Default::default() }).unwrap();
    r.store.update_meta(other, &meter::MetaUpdate { starred: Some(true), ..Default::default() }).unwrap();
    let base = format!("{}/conversation-meta", r.public);
    // Owned ids (any case) come back; someone else's, unknown ones and non-ids are simply absent,
    // as if they didn't exist.
    let ids = format!("{},{CHILD},{other},not%20an%20id,{CTX}", CTX.to_uppercase());
    let (status, body) = get(&format!("{base}?ids={ids}"), Some(OWNER)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body,
        json!({
            CTX: {"manual_name": false, "named_turns": 0, "starred": true},
            CHILD: {"manual_name": false, "named_turns": 0, "starred": false}
        })
    );
    // Commas sent encoded are the same.
    let (_, encoded) = get(&format!("{base}?ids={CTX}%2C{CHILD}"), Some(OWNER)).await;
    assert_eq!(encoded, body);
    // Someone else sees nothing of the owner's.
    let (status, body) = get(&format!("{base}?ids={CTX},{CHILD}"), Some("Bearer someone-else")).await;
    assert_eq!((status, body), (200, json!({})));
    // No ids, no answer to work out.
    let (status, body) = get(&format!("{base}?ids="), Some(OWNER)).await;
    assert_eq!((status, body), (200, json!({})));
    let (status, _) = get(&base, Some(OWNER)).await;
    assert_eq!(status, 400);
    // Too many ids at once.
    let many: Vec<String> =
        (0..=meter::http::MAX_META_IDS).map(|i| format!("01a2eeee-0000-7000-8000-{i:012}")).collect();
    let (status, _) = get(&format!("{base}?ids={}", many.join(",")), Some(OWNER)).await;
    assert_eq!(status, 400);
    // No token, no kagent call.
    let calls = r.kagent.seen_auth.lock().unwrap().len();
    let (status, _) = get(&format!("{base}?ids={CTX}"), None).await;
    assert_eq!(status, 401);
    assert_eq!(r.kagent.seen_auth.lock().unwrap().len(), calls);
}

#[tokio::test]
async fn child_link_needs_token() {
    let r = rig().await;
    let url = format!("{}/internal/child", r.internal);
    let body = json!({"parent": CTX, "child": CHILD, "agent": "kagent/mail"});
    let person = Some(OWNER);
    assert_eq!(post_as(&url, None, person, body.clone()).await, 401);
    assert_eq!(post_as(&url, Some("Bearer wrong"), person, body.clone()).await, 401);
    // The namer's token is not the child token.
    assert_eq!(post_as(&url, Some(&format!("Bearer {NAMING_TOKEN}")), person, body.clone()).await, 401);
    let auth = format!("Bearer {CHILD_TOKEN}");
    // Without the person's token nothing can be checked.
    assert_eq!(post_as(&url, Some(&auth), None, body.clone()).await, 401);
    assert_eq!(post_as(&url, Some(&auth), person, body.clone()).await, 204);
    assert_eq!(post_as(&url, Some(&auth), person, body).await, 204, "a repeat link is fine");
    let s = r.store.summary(CTX, &Prices::default()).unwrap();
    assert_eq!(s.children.len(), 1);
    assert_eq!(s.children[0].agent, "kagent/mail");
    // Both ids were checked with the person's own token, which was never meter's.
    let seen = r.kagent.seen_auth.lock().unwrap().clone();
    assert!(seen.len() >= 2 && seen.iter().all(|a| a == OWNER), "{seen:?}");
    // A link back up is refused, never a 500.
    let cycle = json!({"parent": CHILD, "child": CTX, "agent": "kagent/assistant"});
    assert_eq!(post_as(&url, Some(&auth), person, cycle).await, 409);
    for bad in [
        json!({"parent": CTX, "child": CTX, "agent": "kagent/mail"}),
        json!({"parent": CTX, "child": "naming:x", "agent": "kagent/mail"}),
        json!({"parent": CTX, "child": CHILD, "agent": "mail"}),
        json!({"parent": CTX, "child": CHILD}),
        json!("x"),
    ] {
        assert_eq!(post_as(&url, Some(&auth), person, bad.clone()).await, 400, "{bad}");
    }
}

#[tokio::test]
async fn child_link_refused_unless_the_person_owns_both() {
    let r = rig().await;
    let url = format!("{}/internal/child", r.internal);
    let auth = format!("Bearer {CHILD_TOKEN}");
    let foreign = "01a2dddd-0000-7000-8000-000000000004";
    // Someone else's conversation as the child, or as the parent.
    for body in [
        json!({"parent": CTX, "child": foreign, "agent": "kagent/mail"}),
        json!({"parent": foreign, "child": CHILD, "agent": "kagent/mail"}),
    ] {
        assert_eq!(post_as(&url, Some(&auth), Some(OWNER), body.clone()).await, 403, "{body}");
    }
    // The right ids with another person's token.
    let body = json!({"parent": CTX, "child": CHILD, "agent": "kagent/mail"});
    assert_eq!(post_as(&url, Some(&auth), Some("Bearer someone-else"), body).await, 403);
    assert!(r.store.summary(CTX, &Prices::default()).unwrap().children.is_empty());
    // So the first link for CHILD is still the owner's to make.
    let body = json!({"parent": CTX, "child": CHILD, "agent": "kagent/mail"});
    assert_eq!(post_as(&url, Some(&auth), Some(OWNER), body).await, 204);
}

/// A child link delegate-mcp couldn't make (after its retries) marks the parent: its usage is
/// shown partial, never as an exact total.
#[tokio::test]
async fn unlinked_child_marks_the_parent_partial() {
    let r = rig().await;
    let url = format!("{}/internal/unlinked", r.internal);
    let auth = format!("Bearer {CHILD_TOKEN}");
    let body = json!({"parent": CTX, "agent": "kagent/mail"});
    assert_eq!(post_as(&url, None, Some(OWNER), body.clone()).await, 401);
    assert_eq!(post_as(&url, Some(&format!("Bearer {NAMING_TOKEN}")), Some(OWNER), body.clone()).await, 401);
    assert_eq!(post_as(&url, Some(&auth), None, body.clone()).await, 401);
    // Not the person's: refused, nothing marked.
    let foreign = json!({"parent": "01a2dddd-0000-7000-8000-000000000004", "agent": "kagent/mail"});
    assert_eq!(post_as(&url, Some(&auth), Some(OWNER), foreign).await, 403);
    assert_eq!(post_as(&url, Some(&auth), Some("Bearer someone-else"), body.clone()).await, 403);
    for bad in [json!({"parent": "naming:x", "agent": "kagent/mail"}), json!({"parent": CTX}), json!("x")] {
        assert_eq!(post_as(&url, Some(&auth), Some(OWNER), bad.clone()).await, 400, "{bad}");
    }
    r.store.record(&record(CTX, "msg_own", 10, 1)).unwrap();
    let (_, before) = get(&format!("{}/usage/{CTX}", r.public), Some(OWNER)).await;
    assert_eq!(before["partial"], false);
    assert_eq!(post_as(&url, Some(&auth), Some(OWNER), body.clone()).await, 204);
    assert_eq!(post_as(&url, Some(&auth), Some(OWNER), body).await, 204, "a repeat is fine");
    let (status, after) = get(&format!("{}/usage/{CTX}", r.public), Some(OWNER)).await;
    assert_eq!(status, 200, "{after}");
    assert_eq!(after["partial"], true);
    let s = post_json(
        &format!("{}/internal/unlinked", r.public),
        Some(&auth),
        json!({"parent": CTX, "agent": "kagent/mail"}),
    )
    .await;
    assert_eq!(s, 404, "not on the public port");
}

#[tokio::test]
async fn usage_excludes_children_the_caller_does_not_own() {
    let r = rig().await;
    let foreign = "01a2eeee-0000-7000-8000-000000000005";
    r.store.record(&record(CTX, "msg_own", 10, 1)).unwrap();
    r.store.record(&record(foreign, "msg_foreign", 99_999, 77_777)).unwrap();
    // A forged link straight into the store: kagent doesn't show `foreign` to the owner.
    r.store.link_child(CTX, foreign, "kagent/secret-agent").unwrap();
    let (status, body) = get(&format!("{}/usage/{CTX}", r.public), Some(OWNER)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["children"], json!([]));
    let text = body.to_string();
    assert!(!text.contains(foreign) && !text.contains("secret-agent") && !text.contains("99999"), "{text}");
    assert_eq!(body["models"][0]["input"], 10);
    assert_eq!(body["partial"], false);
}

#[tokio::test]
async fn usage_beyond_the_check_cap_is_partial() {
    let r = rig().await;
    let n = meter::http::MAX_CHILD_CHECKS + 1;
    for i in 0..n {
        let child = format!("01a2f000-0000-7000-8000-{i:012}");
        r.kagent.sessions.lock().unwrap().insert(child.clone(), rfc3339(now()));
        r.store.link_child(CTX, &child, "kagent/mail").unwrap();
    }
    let (status, body) = get(&format!("{}/usage/{CTX}", r.public), Some(OWNER)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["children"].as_array().unwrap().len(), meter::http::MAX_CHILD_CHECKS);
    assert_eq!(body["partial"], true, "unchecked children are left out, so the total isn't complete");
}

#[tokio::test]
async fn naming_report_cannot_move_a_record() {
    let r = rig().await;
    let other = "01a2cccc-0000-7000-8000-000000000003";
    r.store.record(&record(CTX, "msg_taken", 500, 5)).unwrap();
    let url = format!("{}/internal/naming", r.internal);
    let body =
        json!({"context": other, "model": "claude-haiku-4-5", "input": 1, "output": 1, "response_id": "msg_taken"});
    assert_eq!(post_json(&url, Some(&format!("Bearer {NAMING_TOKEN}")), body).await, 204);
    let own = r.store.summary(CTX, &Prices::default()).unwrap();
    assert_eq!(own.models[0].input, 500, "the conversation's record stays where it was");
    assert_eq!(r.store.summary(other, &Prices::default()).unwrap().naming.unwrap().input, 1);
}

#[tokio::test]
async fn naming_usage_needs_its_own_token() {
    let r = rig().await;
    let url = format!("{}/internal/naming", r.internal);
    let body = json!({"context": CTX, "model": "claude-haiku-4-5", "input": 300, "output": 12});
    assert_eq!(post_json(&url, None, body.clone()).await, 401);
    assert_eq!(post_json(&url, Some(&format!("Bearer {CHILD_TOKEN}")), body.clone()).await, 401);
    let auth = format!("Bearer {NAMING_TOKEN}");
    assert_eq!(post_json(&url, Some(&auth), body).await, 204);
    let s = r.store.summary(CTX, &Prices::default()).unwrap();
    let naming = s.naming.expect("naming line");
    assert_eq!((naming.input, naming.output), (300, 12));
    assert!(s.models.is_empty(), "naming isn't the conversation's own usage");
    for bad in [
        json!({"context": "naming:x", "model": "m", "input": 1, "output": 1}),
        json!({"context": CTX, "model": "m", "input": -1, "output": 1}),
        json!({"context": CTX, "model": "m"}),
    ] {
        assert_eq!(post_json(&url, Some(&auth), bad.clone()).await, 400, "{bad}");
    }
}

#[tokio::test]
async fn internal_routes_are_not_public() {
    let r = rig().await;
    let body = json!({"parent": CTX, "child": CHILD, "agent": "kagent/mail"});
    let s = post_json(&format!("{}/internal/child", r.public), Some(&format!("Bearer {CHILD_TOKEN}")), body).await;
    assert_eq!(s, 404);
    let (s, _) = get(&format!("{}/usage/{CTX}", r.internal), Some(OWNER)).await;
    assert_eq!(s, 404);
}

fn kv(key: &str, v: Av) -> KeyValue {
    KeyValue { key: key.into(), value: Some(AnyValue { value: Some(v) }) }
}

fn log_record(sub: &str, id: &str, input: i64, output: i64, extra: Vec<KeyValue>) -> LogRecord {
    let mut attributes = vec![
        kv("jwt.sub", Av::StringValue(sub.into())),
        kv("gen_ai.operation.name", Av::StringValue("chat".into())),
        kv("gen_ai.request.model", Av::StringValue("claude-haiku-4-5".into())),
        kv("gen_ai.response.model", Av::StringValue("claude-haiku-4-5".into())),
        kv("gen_ai.response.id", Av::StringValue(id.into())),
        kv("gen_ai.usage.input_tokens", Av::IntValue(input)),
        kv("gen_ai.usage.cache_read.input_tokens", Av::IntValue(1000)),
        kv("gen_ai.usage.cache_creation.input_tokens", Av::IntValue(200)),
        kv("gen_ai.usage.output_tokens", Av::IntValue(output)),
    ];
    // An extra attribute replaces one of the same key.
    attributes.retain(|a| !extra.iter().any(|e| e.key == a.key));
    attributes.extend(extra);
    LogRecord { time_unix_nano: (now() as u64) * 1_000_000_000, attributes, ..LogRecord::default() }
}

fn export(records: Vec<LogRecord>) -> Vec<u8> {
    ExportLogsServiceRequest {
        resource_logs: vec![ResourceLogs { scope_logs: vec![ScopeLogs { log_records: records }] }],
    }
    .encode_to_vec()
}

async fn post_logs(base: &str, body: Vec<u8>) -> u16 {
    reqwest::Client::new()
        .post(format!("{base}/v1/logs"))
        .header("content-type", "application/x-protobuf")
        .body(body)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

/// Polls until `f` holds (the worker stores asynchronously).
async fn eventually(mut f: impl FnMut() -> bool) {
    for _ in 0..200 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("condition never held");
}

#[tokio::test]
async fn ingest_counts_gap_on_garbage() {
    let r = rig().await;
    let t = now();
    assert!(!r.store.summary_with_activity(CTX, &Prices::default(), &[t]).unwrap().gaps);
    assert_eq!(post_logs(&r.ingest, b"\xff\xff\xff not protobuf".to_vec()).await, 200);
    let store = r.store.clone();
    eventually(|| store.summary_with_activity(CTX, &Prices::default(), &[t]).unwrap().gaps).await;
}

#[tokio::test]
async fn ingest_stores_session_usage_only() {
    let r = rig().await;
    let sub = format!("actor/kagent/session-{}", CTX.to_uppercase());
    let records = vec![
        log_record(&sub, "msg_json", 1211, 7, vec![]),
        // The same response again: counted once.
        log_record(&sub, "msg_json", 1211, 7, vec![]),
        // A stream cut short: kept, flagged partial.
        log_record(
            &sub,
            "msg_cut",
            2313,
            1,
            vec![
                kv("error", Av::StringValue("response body failed".into())),
                kv("agw.ai.time_to_first_token", Av::IntValue(3)),
            ],
        ),
        // A response id the store won't keep: stored without it.
        log_record(&sub, "bad id!", 1300, 3, vec![]),
        // count_tokens: not usage.
        log_record(&sub, "msg_count", 42, 0, vec![kv("gen_ai.operation.name", Av::StringValue("count_tokens".into()))]),
        // The namer's own token: its usage comes through /internal/naming.
        log_record("system/serviceaccount/meter/namer", "msg_namer", 500, 20, vec![]),
        // No subject at all.
        LogRecord { attributes: vec![kv("gen_ai.usage.output_tokens", Av::IntValue(5))], ..LogRecord::default() },
    ];
    assert_eq!(post_logs(&r.ingest, export(records)).await, 200);
    let store = r.store.clone();
    eventually(|| store.summary(CTX, &Prices::default()).unwrap().models.first().is_some_and(|m| m.requests == 3))
        .await;
    let s = r.store.summary(CTX, &Prices::default()).unwrap();
    assert_eq!(s.models.len(), 1);
    let m = &s.models[0];
    assert_eq!((m.requests, m.input, m.output), (3, 1211 + 2313 + 1300, 7 + 1 + 3));
    assert_eq!((m.cache_read, m.cache_write), (3000, 600));
    assert!(s.partial);
    assert!(s.naming.is_none());
    assert!(!s.gaps);
}

#[tokio::test]
async fn usage_flags_gap_from_child_activity() {
    let r = rig().await;
    let t0 = now() - 10_000;
    // meter ran at t0..t0+10, was down until t0+1000.
    let run = r.store.begin_run(t0).unwrap();
    r.store.heartbeat(run, t0 + 10).unwrap();
    r.store.begin_run(t0 + 1000).unwrap();
    // The conversation was last active long after; its child was active inside the down-window.
    r.kagent.sessions.lock().unwrap().insert(CTX.into(), rfc3339(t0 + 3000));
    r.kagent.sessions.lock().unwrap().insert(CHILD.into(), rfc3339(t0 + 500));
    r.store.link_child(CTX, CHILD, "kagent/mail").unwrap();
    let (status, body) = get(&format!("{}/usage/{CTX}", r.public), Some(OWNER)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["gaps"], true);
    // Without the child's activity there is no gap: the conversation's own window is after it.
    assert!(!r.store.summary_with_activity(CTX, &Prices::default(), &[t0 + 3000]).unwrap().gaps);
}
