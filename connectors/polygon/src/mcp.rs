//! The MCP face (the `server.py` equivalent): the Polygon tools, which call Polygon through
//! `connector_core::Upstream` with the key as a Bearer header and shape the reply with the core.
//! The StreamableHTTP service at `/mcp` is `connector_core::mcp::router`.

use connector_core::lenient::parse_body;
use connector_core::mcp::{error_result, text_result};
use connector_core::{ConnectorError, Secret, Upstream, UpstreamAuth};
use polygon_mcp::{
    DailyBarsArgs, SERVICE, Shaped, TickerArgs, TickerNewsArgs, ToolCall, build_request, shape_response, validate,
};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, Implementation, ServerCapabilities, ServerConfig};
use rmcp::{ServerHandler, tool, tool_handler, tool_router};

/// The MCP server: holds the Polygon upstream and key (the key never leaves this pod).
#[derive(Clone)]
pub struct Polygon {
    upstream: Upstream,
    auth: UpstreamAuth,
}

impl Polygon {
    pub fn new(upstream: Upstream, key: Secret) -> Polygon {
        Polygon { upstream, auth: UpstreamAuth::Bearer(key) }
    }

    /// One tool call: check it, build the request, call Polygon, shape the reply. Every outcome,
    /// errors included, is an ordinary tool result carrying JSON text (as in Python).
    async fn call(&self, call: ToolCall) -> CallToolResult {
        match self.fetch(call).await {
            Ok(shaped) => text_result(&shaped),
            Err(e) => error_result(&e, SERVICE),
        }
    }

    async fn fetch(&self, call: ToolCall) -> Result<Shaped, ConnectorError> {
        validate(&call)?;
        let req = build_request(&call);
        let resp = self.upstream.get(&req.path, &req.query, &[], &self.auth).await?;
        shape_response(call.tool(), resp.status, &parse_body(&resp.text))
    }
}

#[tool_router]
impl Polygon {
    #[tool(
        description = "Daily open/high/low/close/volume bars for a US stock over a date range (dates as YYYY-MM-DD). Data is delayed / end-of-day."
    )]
    async fn polygon_daily_bars(&self, Parameters(a): Parameters<DailyBarsArgs>) -> CallToolResult {
        self.call(ToolCall::DailyBars { ticker: a.ticker, from: a.from_date, to: a.to_date }).await
    }

    #[tool(description = "The previous trading day's open/high/low/close and volume for a US stock.")]
    async fn polygon_previous_close(&self, Parameters(a): Parameters<TickerArgs>) -> CallToolResult {
        self.call(ToolCall::PreviousClose { ticker: a.ticker }).await
    }

    #[tool(description = "Reference details for a US stock ticker: company name, exchange, description, employees.")]
    async fn polygon_ticker_details(&self, Parameters(a): Parameters<TickerArgs>) -> CallToolResult {
        self.call(ToolCall::TickerDetails { ticker: a.ticker }).await
    }

    #[tool(description = "Recent news articles about a US stock ticker (default 5).")]
    async fn polygon_ticker_news(&self, Parameters(a): Parameters<TickerNewsArgs>) -> CallToolResult {
        self.call(ToolCall::TickerNews { ticker: a.ticker, limit: a.limit }).await
    }

    #[tool(description = "Whether US stock markets are currently open.")]
    async fn polygon_market_status(&self) -> CallToolResult {
        self.call(ToolCall::MarketStatus).await
    }
}

#[tool_handler]
impl ServerHandler for Polygon {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("polygon", env!("CARGO_PKG_VERSION")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::{Request, State};
    use axum::http::{HeaderMap, StatusCode};
    use connector_core::mcp::router;
    use serde_json::{Value, json};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    const PREV_AAPL: &str = r#"{"ticker":"AAPL","status":"OK","results":[{"T":"AAPL","t":1796688000000,"o":350.63,"h":354.7,"l":348.16,"c":354.05,"v":38083153.0}]}"#;
    const INIT: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#;

    /// What the stub Polygon saw: (Authorization header, path, query string) per request.
    type Seen = Arc<Mutex<Vec<(String, String, String)>>>;

    async fn stub_polygon() -> (String, Seen) {
        let seen: Seen = Arc::default();
        async fn handle(State(seen): State<Seen>, req: Request) -> (StatusCode, String) {
            let auth = req.headers().get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
            let path = req.uri().path().to_string();
            let query = req.uri().query().unwrap_or("").to_string();
            seen.lock().unwrap().push((auth, path.clone(), query));
            match path.as_str() {
                "/v2/aggs/ticker/AAPL/prev" => (StatusCode::OK, PREV_AAPL.into()),
                "/v2/aggs/ticker/RATE/prev" => {
                    (StatusCode::TOO_MANY_REQUESTS, r#"{"status":"ERROR","error":"exceeded the request limit"}"#.into())
                }
                "/v2/reference/news" => (StatusCode::OK, r#"{"status":"OK","results":[]}"#.into()),
                _ => (StatusCode::NOT_FOUND, r#"{"status":"NOT_FOUND","message":"no route"}"#.into()),
            }
        }
        let app = axum::Router::new().fallback(handle).with_state(seen.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}"), seen)
    }

    async fn serve(base: String, shutdown: CancellationToken) -> String {
        let upstream = Upstream::with_override("polygon-mcp", &base).unwrap();
        let app = router(Polygon::new(upstream, Secret::new("parity-key\n".into())), shutdown);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}/mcp")
    }

    fn client() -> reqwest::Client {
        reqwest::Client::builder().timeout(Duration::from_secs(5)).build().unwrap()
    }

    /// POST one JSON-RPC message, as the probe does: the last `data: ` or `{` line is the reply.
    async fn mcp(client: &reqwest::Client, url: &str, sid: Option<&str>, body: &str) -> (StatusCode, HeaderMap, Value) {
        let mut req = client
            .post(url)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("host", "polygon-mcp.polygon.svc.cluster.local:8080")
            .body(body.to_string());
        if let Some(sid) = sid {
            req = req.header("mcp-session-id", sid);
        }
        let resp = req.send().await.expect("send");
        let status = resp.status();
        let headers = resp.headers().clone();
        let text = resp.text().await.expect("the response body completes");
        let last = text
            .lines()
            .filter_map(|l| l.strip_prefix("data: ").or_else(|| l.starts_with('{').then_some(l)))
            .next_back();
        let value = last.and_then(|l| serde_json::from_str(l).ok()).unwrap_or(Value::Null);
        (status, headers, value)
    }

    /// A ready session: initialize, then notifications/initialized. Returns the session id.
    async fn session(client: &reqwest::Client, url: &str) -> String {
        let (status, headers, _) = mcp(client, url, None, INIT).await;
        assert_eq!(status, StatusCode::OK);
        let sid = headers.get("mcp-session-id").expect("mcp-session-id").to_str().unwrap().to_string();
        let (status, _, _) =
            mcp(client, url, Some(&sid), r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        sid
    }

    async fn call_tool(client: &reqwest::Client, url: &str, sid: &str, name: &str, args: Value) -> Value {
        let body = json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":name,"arguments":args}});
        mcp(client, url, Some(sid), &body.to_string()).await.2
    }

    fn golden() -> Value {
        serde_json::from_str(include_str!("../parity/python.json")).unwrap()
    }

    #[test]
    fn idle_sessions_last_as_long_as_pythons() {
        // mcp 2.3.0's StreamableHTTPSessionManager closes a stateful session after 1800 s idle;
        // rmcp's default is 300 s, which would drop an agent's session during a normal pause.
        let manager = connector_core::mcp::session_manager();
        assert_eq!(manager.session_config.keep_alive, Some(Duration::from_secs(1800)));
    }

    #[tokio::test]
    async fn accepts_cluster_host_header() {
        let (base, _) = stub_polygon().await;
        let url = serve(base, CancellationToken::new()).await;
        let (status, headers, value) = mcp(&client(), &url, None, INIT).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert!(headers.contains_key("mcp-session-id"));
    }

    #[tokio::test]
    async fn post_responses_complete() {
        let (base, _) = stub_polygon().await;
        let url = serve(base, CancellationToken::new()).await;
        let c = client();
        let sid = session(&c, &url).await; // initialize + notifications/initialized (202)
        let (_, _, list) = mcp(&c, &url, Some(&sid), r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#).await;
        assert!(list["result"]["tools"].is_array(), "{list}");
        let call = call_tool(&c, &url, &sid, "polygon_previous_close", json!({"ticker":"AAPL"})).await;
        assert!(call["result"]["content"].is_array(), "{call}");
    }

    #[tokio::test]
    async fn lists_the_five_tools_with_python_schemas() {
        let (base, _) = stub_polygon().await;
        let url = serve(base, CancellationToken::new()).await;
        let c = client();
        let sid = session(&c, &url).await;
        let (_, _, list) = mcp(&c, &url, Some(&sid), r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#).await;
        let tools = list["result"]["tools"].as_array().unwrap();
        let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        names.sort();
        assert_eq!(
            names,
            [
                "polygon_daily_bars",
                "polygon_market_status",
                "polygon_previous_close",
                "polygon_ticker_details",
                "polygon_ticker_news"
            ]
        );
        let tool = |n: &str| tools.iter().find(|t| t["name"] == n).unwrap().clone();
        let mut req: Vec<String> =
            serde_json::from_value(tool("polygon_daily_bars")["inputSchema"]["required"].clone()).unwrap();
        req.sort();
        assert_eq!(req, ["from_date", "ticker", "to_date"]);
        let limit = &tool("polygon_ticker_news")["inputSchema"]["properties"]["limit"];
        assert_eq!(limit["type"], "integer");
        assert_eq!(limit["default"], 5);
        for g in golden()["tools"].as_array().unwrap() {
            let name = g["name"].as_str().unwrap();
            assert_eq!(tool(name)["description"], g["description"], "{name}");
            assert!(tool(name).get("outputSchema").is_none() == g["output"].is_null(), "{name}");
        }
    }

    #[tokio::test]
    async fn previous_close_goes_through_with_trimmed_bearer() {
        let (base, seen) = stub_polygon().await;
        let url = serve(base, CancellationToken::new()).await;
        let c = client();
        let sid = session(&c, &url).await;
        let r = call_tool(&c, &url, &sid, "polygon_previous_close", json!({"ticker":"AAPL"})).await;
        let text = r["result"]["content"][0]["text"].as_str().unwrap();
        let v: Value = serde_json::from_str(text).unwrap();
        assert_eq!(v["close"], 354.05);
        let g = golden();
        assert_eq!(text, g["prev_aapl_raw"].as_str().unwrap());
        assert_eq!(r["result"]["isError"], g["prev_aapl"]["isError"]);
        assert_eq!(r["result"].get("structuredContent").cloned().unwrap_or(Value::Null), g["prev_aapl"]["structured"]);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, "Bearer parity-key");
        assert_eq!(seen[0].2, "adjusted=true");
    }

    #[tokio::test]
    async fn polygon_error_is_a_normal_result() {
        let (base, _) = stub_polygon().await;
        let url = serve(base, CancellationToken::new()).await;
        let c = client();
        let sid = session(&c, &url).await;
        let r = call_tool(&c, &url, &sid, "polygon_previous_close", json!({"ticker":"RATE"})).await;
        assert_eq!(r["result"]["isError"], false);
        let v: Value = serde_json::from_str(r["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(v, json!({"error":"polygon returned 429: exceeded the request limit"}));
    }

    #[tokio::test]
    async fn news_limit_is_lenient() {
        let (base, seen) = stub_polygon().await;
        let url = serve(base, CancellationToken::new()).await;
        let c = client();
        let sid = session(&c, &url).await;
        let r = call_tool(&c, &url, &sid, "polygon_ticker_news", json!({"ticker":"AAPL","limit":"3"})).await;
        assert_eq!(r["result"]["isError"], false, "{r}");
        call_tool(&c, &url, &sid, "polygon_ticker_news", json!({"ticker":"AAPL"})).await;
        let seen = seen.lock().unwrap();
        let queries: Vec<&str> = seen.iter().map(|s| s.2.as_str()).collect();
        assert_eq!(queries, ["ticker=AAPL&limit=3", "ticker=AAPL&limit=5"]);
    }

    #[tokio::test]
    async fn unreachable_polygon_is_readable() {
        let url = serve("http://127.0.0.1:1".into(), CancellationToken::new()).await;
        let c = client();
        let sid = session(&c, &url).await;
        let r = call_tool(&c, &url, &sid, "polygon_market_status", json!({})).await;
        let v: Value = serde_json::from_str(r["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert!(v["error"].as_str().unwrap().starts_with("could not reach polygon: "), "{v}");
    }

    #[tokio::test]
    async fn cancel_ends_open_streams() {
        let (base, _) = stub_polygon().await;
        let token = CancellationToken::new();
        let url = serve(base, token.clone()).await;
        let c = reqwest::Client::new();
        let sid = session(&c, &url).await;
        let resp = c
            .get(&url)
            .header("accept", "text/event-stream")
            .header("host", "polygon-mcp.polygon.svc.cluster.local:8080")
            .header("mcp-session-id", &sid)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        token.cancel();
        let ended = tokio::time::timeout(Duration::from_secs(2), resp.bytes()).await;
        assert!(ended.is_ok(), "the SSE stream stayed open after cancel");
    }
}
