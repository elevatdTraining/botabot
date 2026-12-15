//! charts-mcp: the `show_chart` tool. It checks a chart with `chart_spec::validate` and answers
//! `"shown"` or `"invalid: <errors>"` (an ordinary result the model can act on). The desktop app
//! draws the chart from the call's arguments, which it validates again with the same rules.
//!
//! A call may instead carry `{"ref": {"conversation", "call"}}`: a chart another agent (the coder)
//! already showed, as delegate-mcp's `chart:` line names it. Only the ref's shape is checked here;
//! the app loads the chart from that conversation's history, and only if it is one of the asking
//! conversation's own children.
//!
//! The server holds nothing and calls nothing: no upstream, no secrets, no storage. Its one log
//! line per call names the chart type and point count only (or "ref"), never a label, a value or
//! an id.

use axum::http::StatusCode;
use axum::routing::get;
use chart_spec::{Chart, ChartRef, ShowChart};
use rmcp::handler::server::common::schema_for_input;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, JsonObject, ServerCapabilities, ServerConfig};
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// What the model reads about the tool: the schema in brief, the caps, that percent values are
/// fractions, how x values are drawn, and the reference form.
pub const DESCRIPTION: &str = "Show the person a chart in this conversation: line, area, bar, candlestick or pie. \
Pass the data itself; call it once per chart, then write a short summary of what the chart shows. \
Arguments: {\"type\": \"line\"|\"area\"|\"bar\"|\"candlestick\"|\"pie\", \"title\": text (at most 80 characters), \
\"subtitle\": optional text (at most 120, e.g. \"rebased to 100 on 1 Oct\"), \
\"x\": {\"kind\": \"date\"|\"category\"|\"number\", \"label\": optional text (at most 40)}, \
\"y\": optional {\"label\": text (at most 40), \"unit\": text (at most 12, e.g. \"USD\"), \"format\": \"number\"|\"percent\"|\"currency\"}, \
\"series\": [{\"name\": text (at most 40), \"points\": [[x, y], ...]}]}. \
Candlestick points are [x, open, high, low, close]. Dates are \"YYYY-MM-DD\" (1900 to 2100); a category label is at most 40 characters. Every x in every series is of x.kind. \
Limits: at most 8 series and 2,000 points in total; a pie chart has one series of at most 12 categories, values 0 or more. \
format \"percent\" means each value is a fraction: 0.05 is shown as 5%, so pass 0.05, not 5. \
Points are drawn in x order (categories in the order given); the same x twice in one series is refused. \
x values are drawn evenly spaced, one step each, whatever the gap between them (a weekend leaves no gap). \
The series of one line or area chart should share their x values: only the x values they all have are drawn. \
Nothing over a limit is cut short: the call is refused. \
To show a chart another agent already made, pass only {\"ref\": {\"conversation\": ..., \"call\": ...}} with the ids exactly as its \"chart:\" line gives them, instead of the data. \
Returns \"shown\", or \"invalid: \" and what to fix.";

/// The tool's input schema: [`Chart`]'s properties, none required at the top, plus `ref`
/// ([`ChartRef`]): a chart or a reference. One flat object (no top-level anyOf, which some model
/// APIs refuse); [`chart_spec::validate_call`] decides which it is.
pub fn input_schema() -> std::sync::Arc<JsonObject> {
    let mut schema = (*schema_for_input::<Chart>().expect("Chart's schema is an object")).clone();
    schema.remove("required");
    let reference = schema_for_input::<ChartRef>().expect("ChartRef's schema is an object");
    let mut reference = (*reference).clone();
    reference.remove("$schema");
    reference.remove("title");
    reference.insert(
        "description".into(),
        Value::String(
            "Instead of a chart: a chart another agent made, by the ids its \"chart:\" line gives. Pass it alone."
                .into(),
        ),
    );
    if let Some(Value::Object(props)) = schema.get_mut("properties") {
        props.insert("ref".into(), Value::Object(reference));
    }
    if let Some(Value::String(d)) = schema.get_mut("description") {
        d.push_str(" Or, alone, a ref to a chart another agent made.");
    }
    std::sync::Arc::new(schema)
}

/// The tool's answer for `args`, and the line to log (chart type and point count only, or "ref").
pub fn show_chart(args: &Value) -> (String, String) {
    match chart_spec::validate_call(args) {
        Ok(ShowChart::Chart(chart)) => {
            ("shown".into(), format!("show_chart type={} points={}", chart.chart_type.name(), chart.point_count()))
        }
        // The shape only: the app loads the chart, and only from its own conversation's children.
        Ok(ShowChart::Ref(_)) => ("shown".into(), "show_chart ref".into()),
        Err(errors) if chart_spec::is_ref(args) => {
            let line = format!("show_chart invalid ref errors={}", errors.len());
            (format!("invalid: {}", errors.join("; ")), line)
        }
        Err(errors) => {
            // Type and count read loosely from the raw arguments; the type only when it is one of
            // the five names, so nothing the model wrote reaches the log.
            let kind = args
                .get("type")
                .and_then(Value::as_str)
                .filter(|t| ["line", "area", "bar", "candlestick", "pie"].contains(t))
                .unwrap_or("unknown");
            let points: usize = args
                .get("series")
                .and_then(Value::as_array)
                .map(|s| s.iter().filter_map(|s| s.get("points")?.as_array().map(Vec::len)).sum())
                .unwrap_or(0);
            let line = format!("show_chart invalid type={kind} points={points} errors={}", errors.len());
            (format!("invalid: {}", errors.join("; ")), line)
        }
    }
}

/// The MCP server. Stateless.
#[derive(Clone, Default)]
pub struct Charts;

#[tool_router]
impl Charts {
    #[tool(
        description = DESCRIPTION,
        input_schema = input_schema(),
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn show_chart(&self, Parameters(args): Parameters<JsonObject>) -> CallToolResult {
        // Raw JSON in, so a bad chart is an "invalid: ..." result the model reads, not a
        // JSON-RPC error; the input schema is still Chart's.
        let (text, log_line) = show_chart(&Value::Object(args));
        log::info!("{log_line}");
        CallToolResult::success(vec![ContentBlock::text(text)])
    }
}

#[tool_handler]
impl ServerHandler for Charts {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("charts", env!("CARGO_PKG_VERSION")))
    }
}

/// The server's logger and its level cap: `RUST_LOG` (info by default), rmcp at error only, and
/// never more detail than info whatever `RUST_LOG` says. rmcp logs whole requests (the chart's
/// labels and values) at trace, and a refused request's message at warn.
pub fn logger() -> (env_logger::Logger, log::LevelFilter) {
    let logger = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .filter_module("rmcp", log::LevelFilter::Error)
        .build();
    let max = logger.filter().min(log::LevelFilter::Info);
    (logger, max)
}

/// Installs [`logger`].
pub fn init_logging() {
    let (logger, max) = logger();
    log::set_boxed_logger(Box::new(logger)).expect("the logger is set once");
    log::set_max_level(max);
}

/// `/mcp` (the tool) and `/healthz` (204).
pub fn app(shutdown: CancellationToken) -> axum::Router {
    connector_core::mcp::router(Charts, shutdown).route("/healthz", get(|| async { StatusCode::NO_CONTENT }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderMap;
    use serde_json::json;
    use std::sync::{Mutex, OnceLock};
    use std::time::Duration;

    const INIT: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#;

    fn valid() -> Value {
        json!({"type": "line", "title": "Secret Title MDY", "subtitle": "rebased to 100",
               "x": {"kind": "date", "label": "Day"}, "y": {"unit": "pts"},
               "series": [{"name": "SeriesNameMDY", "points": [["2026-10-01", 100], ["2026-10-02", 101.25]]},
                          {"name": "SeriesNameSPY", "points": [["2026-10-01", 100], ["2026-10-02", 99.75]]}]})
    }

    // --- the pure function ---

    #[test]
    fn valid_chart_is_shown_and_logged_by_type_and_count() {
        let (text, log) = show_chart(&valid());
        assert_eq!(text, "shown");
        assert_eq!(log, "show_chart type=line points=4");
    }

    #[test]
    fn invalid_chart_names_the_problem_and_logs_no_content() {
        let mut v = valid();
        v["series"][1]["points"][0] = json!(["Q1", 7.5]);
        v["title"] = json!("x".repeat(81));
        let (text, log) = show_chart(&v);
        assert!(text.starts_with("invalid: "), "{text}");
        assert!(text.contains("title") && text.contains("series[1].points[0]"), "{text}");
        assert_eq!(log, "show_chart invalid type=line points=4 errors=2");
    }

    #[test]
    fn unparseable_chart_logs_unknown_type() {
        let (text, log) = show_chart(&json!({"type": "<b>scatter</b>", "title": "MDY"}));
        assert!(text.starts_with("invalid: "), "{text}");
        assert_eq!(log, "show_chart invalid type=unknown points=0 errors=1");
    }

    #[test]
    fn a_ref_is_shown_and_logged_without_its_ids() {
        let r = json!({"ref": {"conversation": "ctx-SecretConv", "call": "toolu_SecretCall"}});
        let (text, log) = show_chart(&r);
        assert_eq!(text, "shown");
        assert_eq!(log, "show_chart ref");
    }

    #[test]
    fn a_bad_ref_is_invalid() {
        let (text, log) = show_chart(&json!({"ref": {"conversation": "../x", "call": "k"}}));
        assert!(text.starts_with("invalid: ref.conversation"), "{text}");
        assert_eq!(log, "show_chart invalid ref errors=1");
        let (text, _) = show_chart(&json!({"ref": {"conversation": "c", "call": "k"}, "type": "line"}));
        assert!(text.starts_with("invalid: ref: a reference is passed alone"), "{text}");
    }

    #[test]
    fn description_says_how_x_is_drawn_and_how_to_pass_a_ref() {
        for needle in [
            "evenly spaced",
            "share",
            "only the x values they all have are drawn",
            "{\"ref\": {\"conversation\"",
            "chart:",
        ] {
            assert!(DESCRIPTION.contains(needle), "{needle:?} not in the description");
        }
    }

    #[test]
    fn input_schema_takes_a_chart_or_a_ref() {
        let schema = Value::Object((*input_schema()).clone());
        assert_eq!(schema["type"], "object");
        assert!(schema.get("required").is_none(), "{schema}");
        assert_eq!(schema["properties"]["title"]["maxLength"], 80);
        let r = &schema["properties"]["ref"];
        assert!(schema.get("anyOf").is_none() && schema.get("oneOf").is_none());
        assert_eq!(r["required"], json!(["conversation", "call"]), "{r}");
        assert_eq!(r["properties"]["call"]["maxLength"], 64, "{r}");
        assert_eq!(r["additionalProperties"], false, "{r}");
    }

    // --- over MCP ---

    async fn serve() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app(CancellationToken::new())).await.unwrap() });
        format!("http://{addr}")
    }

    fn client() -> reqwest::Client {
        reqwest::Client::builder().timeout(Duration::from_secs(5)).build().unwrap()
    }

    /// POST one JSON-RPC message: the last `data: ` or `{` line is the reply.
    async fn mcp(c: &reqwest::Client, url: &str, sid: Option<&str>, body: &str) -> (StatusCode, HeaderMap, Value) {
        let mut req = c
            .post(url)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("host", "charts-mcp.charts.svc.cluster.local:8080")
            .body(body.to_string());
        if let Some(sid) = sid {
            req = req.header("mcp-session-id", sid);
        }
        let resp = req.send().await.expect("send");
        let (status, headers) = (resp.status(), resp.headers().clone());
        let text = resp.text().await.unwrap();
        let last = text
            .lines()
            .filter_map(|l| l.strip_prefix("data: ").or_else(|| l.starts_with('{').then_some(l)))
            .next_back();
        (status, headers, last.and_then(|l| serde_json::from_str(l).ok()).unwrap_or(Value::Null))
    }

    async fn session(c: &reqwest::Client, url: &str) -> String {
        let (status, headers, _) = mcp(c, url, None, INIT).await;
        assert_eq!(status, StatusCode::OK);
        let sid = headers.get("mcp-session-id").unwrap().to_str().unwrap().to_string();
        let (status, _, _) = mcp(c, url, Some(&sid), r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        sid
    }

    async fn call(c: &reqwest::Client, url: &str, sid: &str, args: Value) -> Value {
        let body =
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"show_chart","arguments":args}});
        mcp(c, url, Some(sid), &body.to_string()).await.2
    }

    fn text(r: &Value) -> &str {
        r["result"]["content"][0]["text"].as_str().unwrap_or_else(|| panic!("no text in {r}"))
    }

    #[tokio::test]
    async fn healthz() {
        let base = serve().await;
        let r = client().get(format!("{base}/healthz")).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn lists_show_chart_with_charts_schema() {
        let url = format!("{}/mcp", serve().await);
        let c = client();
        let sid = session(&c, &url).await;
        let (_, _, list) = mcp(&c, &url, Some(&sid), r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#).await;
        let tools = list["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        let t = &tools[0];
        assert_eq!(t["name"], "show_chart");
        assert_eq!(t["description"], DESCRIPTION);
        assert_eq!(t["annotations"]["readOnlyHint"], true);
        assert_eq!(t["annotations"]["openWorldHint"], false);
        let schema = &t["inputSchema"];
        assert_eq!(schema, &Value::Object((*input_schema()).clone()));
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["properties"]["title"]["maxLength"], 80);
        assert!(schema.to_string().contains("candlestick"));
    }

    #[tokio::test]
    async fn valid_call_is_shown() {
        let url = format!("{}/mcp", serve().await);
        let c = client();
        let sid = session(&c, &url).await;
        let r = call(&c, &url, &sid, valid()).await;
        assert_eq!(text(&r), "shown");
        assert_eq!(r["result"]["isError"], false);
        let r = call(&c, &url, &sid, json!({"ref": {"conversation": "ctx-1", "call": "toolu_1"}})).await;
        assert_eq!(text(&r), "shown");
    }

    #[tokio::test]
    async fn invalid_calls_are_readable_results() {
        let url = format!("{}/mcp", serve().await);
        let c = client();
        let sid = session(&c, &url).await;
        let mut v = valid();
        v["series"][0]["points"] = json!([["2026-10-01", 1], ["2026-10-01", 2]]);
        let r = call(&c, &url, &sid, v).await;
        assert!(text(&r).starts_with("invalid: series[0].points: duplicate x"), "{r}");
        let r = call(&c, &url, &sid, json!({"type": "pie"})).await;
        assert!(text(&r).starts_with("invalid: "), "{r}");
        assert!(text(&r).contains("missing field"), "{r}");
        let big: Vec<Value> = (0..2001).map(|i| json!([i, 1])).collect();
        let over =
            json!({"type": "line", "title": "T", "x": {"kind": "number"}, "series": [{"name": "a", "points": big}]});
        let r = call(&c, &url, &sid, over).await;
        assert!(text(&r).contains("2001 points in total, at most 2000"), "{r}");
    }

    // --- logging ---

    /// Every record from every crate, at every level: (level, target, message).
    struct Capture(Mutex<Vec<(log::Level, String, String)>>);
    impl log::Log for Capture {
        fn enabled(&self, _: &log::Metadata) -> bool {
            true
        }
        fn log(&self, r: &log::Record) {
            self.0.lock().unwrap().push((r.level(), r.target().to_string(), r.args().to_string()));
        }
        fn flush(&self) {}
    }

    /// The records the production [`logger`] would write.
    fn logged() -> Vec<String> {
        let (prod, max) = logger();
        all_records()
            .into_iter()
            .filter(|(level, target, _)| {
                *level <= max && prod.matches(&log::Record::builder().level(*level).target(target).build())
            })
            .map(|(level, target, msg)| format!("{level} {target} {msg}"))
            .collect()
    }

    #[test]
    fn rmcp_detail_is_never_logged() {
        let (prod, max) = logger();
        let rec = |level, target| prod.matches(&log::Record::builder().level(level).target(target).build());
        assert!(max <= log::LevelFilter::Info);
        assert!(!rec(log::Level::Warn, "rmcp::service"), "rmcp's refused-request warning carries its message");
        assert!(rec(log::Level::Error, "rmcp::service"));
        assert!(rec(log::Level::Info, "charts_mcp"));
    }

    fn all_records() -> Vec<(log::Level, String, String)> {
        static CAPTURE: OnceLock<&'static Capture> = OnceLock::new();
        let c = CAPTURE.get_or_init(|| {
            let c: &'static Capture = Box::leak(Box::new(Capture(Mutex::new(Vec::new()))));
            let _ = log::set_logger(c);
            log::set_max_level(log::LevelFilter::Trace);
            c
        });
        c.0.lock().unwrap().clone()
    }

    #[tokio::test]
    async fn log_lines_carry_no_labels_or_values() {
        logged(); // install before the calls
        let url = format!("{}/mcp", serve().await);
        let c = client();
        let sid = session(&c, &url).await;
        assert_eq!(text(&call(&c, &url, &sid, valid()).await), "shown");
        let mut bad = valid();
        bad["series"][0]["points"][1] = json!(["2026-10-02", "101.25"]);
        assert!(text(&call(&c, &url, &sid, bad).await).starts_with("invalid: "));
        // rmcp does log the whole request, at trace: the production logger must drop it.
        let raw = all_records();
        assert!(raw.iter().any(|(_, t, m)| t.starts_with("rmcp") && m.contains("Secret Title")), "test sees rmcp");
        let lines = logged();
        let ours: Vec<&String> = lines.iter().filter(|l| l.contains("show_chart")).collect();
        assert!(ours.iter().any(|l| l.ends_with("show_chart type=line points=4")), "{ours:?}");
        assert!(ours.iter().any(|l| l.contains("show_chart invalid type=")), "{ours:?}");
        // Nothing logged by anyone (rmcp included) carries a label or a value from the charts.
        for needle in ["Secret Title", "MDY", "SPY", "rebased", "Day", "pts", "2026-10-0", "101.25", "99.75"] {
            assert!(!lines.iter().any(|l| l.contains(needle)), "{needle:?} logged: {lines:?}");
        }
    }
}
