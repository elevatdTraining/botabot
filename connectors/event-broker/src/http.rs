//! The HTTP face: read-only, no auth (the kagent gateway in front authenticates).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use axum::Json;
use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use connector_core::ConnectorError;
use serde_json::json;

use crate::health::Health;
use crate::store::{BadRequest, Store};

const MAX_ID_LEN: usize = 200;

pub fn router(store: Arc<Store>, health: Arc<Health>) -> Router {
    Router::new()
        .route("/events", get(list))
        .route("/events/{id}", get(one))
        .route(
            "/healthz",
            get(move || async move {
                if health.healthy(Instant::now()) { StatusCode::OK } else { StatusCode::SERVICE_UNAVAILABLE }
            }),
        )
        .with_state(store)
}

fn error(e: ConnectorError) -> Response {
    let status = StatusCode::from_u16(e.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(e.body("event-broker"))).into_response()
}

async fn list(State(store): State<Arc<Store>>, Query(q): Query<HashMap<String, String>>) -> Response {
    let limit = match q.get("limit") {
        None => 0,
        Some(l) => match l.parse::<usize>() {
            Ok(n) => n,
            Err(_) => return error(ConnectorError::Invalid("limit must be a number".into())),
        },
    };
    match store.list(q.get("since").map(String::as_str), q.get("type").map(String::as_str), limit) {
        Ok(events) => Json(json!({ "events": events })).into_response(),
        Err(e) => match e.downcast_ref::<BadRequest>() {
            Some(b) => error(ConnectorError::Invalid(b.0.clone())),
            None => {
                log::error!("list failed: {e:#}");
                (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "internal error" }))).into_response()
            }
        },
    }
}

async fn one(State(store): State<Arc<Store>>, Path(id): Path<String>) -> Response {
    let not_found = || error(ConnectorError::NoData("not found".into()));
    if id.len() > MAX_ID_LEN {
        return not_found();
    }
    match store.get(&id) {
        Ok(Some(e)) => Json(e).into_response(),
        Ok(None) => not_found(),
        Err(e) => {
            log::error!("get failed: {e:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "internal error" }))).into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use events::CloudEvent;
    use std::sync::Arc;
    use std::time::Duration;

    async fn serve() -> (tempfile::TempDir, String) {
        let (d, base, _) = serve_with(Duration::from_secs(300)).await;
        (d, base)
    }

    async fn serve_with(max_age: Duration) -> (tempfile::TempDir, String, Arc<Health>) {
        let health = Arc::new(Health::new(max_age));
        let served = health.clone();
        let d = tempfile::tempdir().unwrap();
        let s = Store::open(&d.path().join("e.db")).unwrap();
        for (id, t) in [("a", "2026-12-21T10:00:00Z"), ("b", "2026-12-21T11:00:00Z")] {
            let mut e = CloudEvent::new("linear", id, "linear://o".into(), "issue", "created", t.into());
            e.data.title = Some("hi".into());
            s.insert(&e).unwrap();
        }
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, router(Arc::new(s), served)).await });
        (d, base, health)
    }

    #[tokio::test]
    async fn healthz_follows_the_consumer() {
        let (_d, base, health) = serve_with(Duration::from_millis(200)).await;
        let url = format!("{base}/healthz");
        assert_eq!(reqwest::get(&url).await.unwrap().status(), 200, "startup grace");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(reqwest::get(&url).await.unwrap().status(), 503);
        health.record_ok();
        assert_eq!(reqwest::get(&url).await.unwrap().status(), 200);
    }

    #[tokio::test]
    async fn http_lists_and_gets() {
        let (_d, base) = serve().await;
        let v: serde_json::Value = reqwest::get(format!("{base}/events")).await.unwrap().json().await.unwrap();
        assert_eq!(v["events"][0]["id"], "linear:b");
        assert_eq!(v["events"].as_array().unwrap().len(), 2);
        let v: serde_json::Value = reqwest::get(format!("{base}/events?since=2026-12-21T10:00:00Z&limit=1"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(v["events"].as_array().unwrap().len(), 1);
        let r = reqwest::get(format!("{base}/events/linear:a")).await.unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(r.json::<serde_json::Value>().await.unwrap()["id"], "linear:a");
        let r = reqwest::get(format!("{base}/events/linear:nope")).await.unwrap();
        assert_eq!(r.status(), 404);
        assert_eq!(r.json::<serde_json::Value>().await.unwrap()["error"], "not found");
        let long = "x".repeat(201);
        assert_eq!(reqwest::get(format!("{base}/events/{long}")).await.unwrap().status(), 404);
        assert_eq!(reqwest::get(format!("{base}/events?limit=abc")).await.unwrap().status(), 400);
        assert_eq!(reqwest::get(format!("{base}/events?since=nope")).await.unwrap().status(), 400);
        assert_eq!(reqwest::get(format!("{base}/healthz")).await.unwrap().status(), 200);
        assert_eq!(reqwest::get(format!("{base}/other")).await.unwrap().status(), 404);
    }
}
