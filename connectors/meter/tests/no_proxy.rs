//! The person's token must never leave through a proxy from the environment: the kagent owner
//! check (shared by meter and namer) and namer's own client ignore `HTTP_PROXY`/`ALL_PROXY`.
//! Its own test binary, because it sets process-wide environment variables.

use std::sync::{Arc, Mutex};

use axum::Json;
use axum::http::HeaderValue;
use axum::routing::{any, post};
use serde_json::{Value, json};

async fn spawn(router: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}")
}

#[tokio::test]
async fn env_proxies_are_ignored() {
    let proxied = Arc::new(Mutex::new(0usize));
    let p = proxied.clone();
    let proxy = spawn(axum::Router::new().fallback(any(move || {
        let p = p.clone();
        async move {
            *p.lock().unwrap() += 1;
            "proxied"
        }
    })))
    .await;
    let kagent = spawn(axum::Router::new().route(
        "/mcp",
        post(|Json(b): Json<Value>| async move {
            let id = b["params"]["arguments"]["session_id"].clone();
            Json(json!({"result": {"structuredContent": {"session": {"id": id}}}}))
        }),
    ))
    .await;
    // SAFETY: this test binary has a single test, so no other thread reads the environment.
    unsafe {
        for k in ["HTTP_PROXY", "http_proxy", "HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"] {
            std::env::set_var(k, &proxy);
        }
        std::env::remove_var("NO_PROXY");
        std::env::remove_var("no_proxy");
    }
    let k = meter::owner::Kagent::new(&kagent).unwrap();
    let ctx = "01a2aaaa-0000-7000-8000-000000000001";
    assert!(k.owns(&HeaderValue::from_static("Bearer person"), ctx).await);
    assert_eq!(*proxied.lock().unwrap(), 0, "the person's token went through the proxy");
}
