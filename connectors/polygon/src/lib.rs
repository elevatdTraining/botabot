//! Pure request/response logic for the Polygon tools (the `polygon.py` equivalent). No network.
//!
//! `build_request` maps a tool call to a Polygon REST request (the API key is never here; the
//! server adds it as an Authorization header). `shape_response` trims Polygon's payload to a
//! compact shape, and turns any non-200 into a readable error instead of failing or returning
//! empty data. Shapes keep `polygon.py`'s key order, and every field is the source JSON value, so
//! number types pass through unchanged (`38083153.0` stays a float).

use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};

/// The five tools the server offers (the gateway allows four; `MarketStatus` is withheld there).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tool {
    DailyBars,
    PreviousClose,
    TickerDetails,
    TickerNews,
    MarketStatus,
}

impl Tool {
    pub fn name(self) -> &'static str {
        match self {
            Tool::DailyBars => "polygon_daily_bars",
            Tool::PreviousClose => "polygon_previous_close",
            Tool::TickerDetails => "polygon_ticker_details",
            Tool::TickerNews => "polygon_ticker_news",
            Tool::MarketStatus => "polygon_market_status",
        }
    }
}

/// One tool call with its arguments, as the face hands it to the core.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolCall {
    DailyBars { ticker: String, from: String, to: String },
    PreviousClose { ticker: String },
    TickerDetails { ticker: String },
    TickerNews { ticker: String, limit: i64 },
    MarketStatus,
}

impl ToolCall {
    pub fn tool(&self) -> Tool {
        match self {
            ToolCall::DailyBars { .. } => Tool::DailyBars,
            ToolCall::PreviousClose { .. } => Tool::PreviousClose,
            ToolCall::TickerDetails { .. } => Tool::TickerDetails,
            ToolCall::TickerNews { .. } => Tool::TickerNews,
            ToolCall::MarketStatus => Tool::MarketStatus,
        }
    }
}

/// A Polygon REST request, without the key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolygonRequest {
    pub method: &'static str,
    pub url: String,
    pub query: Vec<(&'static str, String)>,
}

/// The Authorization header for Polygon. Trims the key, since one read from a Secret file keeps a
/// trailing newline that makes the header value illegal.
pub fn auth_header(key: &str) -> (&'static str, String) {
    ("Authorization", format!("Bearer {}", key.trim()))
}

/// Refuses arguments that could change which Polygon endpoint is called. Tickers and dates are
/// spliced into the URL path, so "../" in one would reach other endpoints, including the market
/// status the gateway withholds. (The Python server had the same hole.) Tickers: letters,
/// digits, `.`, `-` and `:` (`BRK.A`, `X:BTCUSD`, option symbols), never `..`, at most 32
/// characters. Dates: `YYYY-MM-DD`.
pub fn validate(call: &ToolCall) -> Result<(), String> {
    fn ticker(t: &str) -> Result<(), String> {
        let chars_ok = t.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'));
        if t.is_empty() || t.len() > 32 || !chars_ok || t.contains("..") {
            return Err(format!("invalid ticker {t:?}: use a symbol like AAPL, BRK.A or X:BTCUSD"));
        }
        Ok(())
    }
    fn date(d: &str) -> Result<(), String> {
        let b = d.as_bytes();
        let shape_ok = b.len() == 10
            && b.iter().enumerate().all(|(i, c)| if i == 4 || i == 7 { *c == b'-' } else { c.is_ascii_digit() });
        if !shape_ok {
            return Err(format!("invalid date {d:?}: use YYYY-MM-DD"));
        }
        Ok(())
    }
    match call {
        ToolCall::DailyBars { ticker: t, from, to } => ticker(t).and(date(from)).and(date(to)),
        ToolCall::PreviousClose { ticker: t } | ToolCall::TickerDetails { ticker: t } => ticker(t),
        ToolCall::TickerNews { ticker: t, .. } => ticker(t),
        ToolCall::MarketStatus => Ok(()),
    }
}

pub fn build_request(call: &ToolCall, base_url: &str) -> PolygonRequest {
    let get = |url: String, query: Vec<(&'static str, String)>| PolygonRequest { method: "GET", url, query };
    match call {
        ToolCall::DailyBars { ticker, from, to } => get(
            format!("{base_url}/v2/aggs/ticker/{ticker}/range/1/day/{from}/{to}"),
            vec![("adjusted", "true".into()), ("sort", "asc".into())],
        ),
        ToolCall::PreviousClose { ticker } => {
            get(format!("{base_url}/v2/aggs/ticker/{ticker}/prev"), vec![("adjusted", "true".into())])
        }
        ToolCall::TickerDetails { ticker } => get(format!("{base_url}/v3/reference/tickers/{ticker}"), vec![]),
        ToolCall::TickerNews { ticker, limit } => get(
            format!("{base_url}/v2/reference/news"),
            vec![("ticker", ticker.clone()), ("limit", limit.to_string())],
        ),
        ToolCall::MarketStatus => get(format!("{base_url}/v1/marketstatus/now"), vec![]),
    }
}

/// A response body as JSON, or `{"error": <first 200 chars of the text>}` when it isn't JSON
/// (Python's `r.text[:200]`; cut on a char boundary, never mid-character).
pub fn parse_body(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|_| json!({ "error": text.chars().take(200).collect::<String>() }))
}

#[derive(Serialize, Debug)]
pub struct Bar {
    pub date: Value,
    pub open: Value,
    pub high: Value,
    pub low: Value,
    pub close: Value,
    pub volume: Value,
}

#[derive(Serialize, Debug)]
pub struct NewsItem {
    pub title: Value,
    pub url: Value,
    pub published: Value,
    pub publisher: Value,
}

/// A shaped tool result. Field order is `polygon.py`'s key order.
#[derive(Serialize, Debug)]
#[serde(untagged)]
pub enum Shaped {
    Error {
        error: String,
    },
    Bars {
        bars: Vec<Bar>,
    },
    PreviousClose {
        ticker: Value,
        date: Value,
        open: Value,
        high: Value,
        low: Value,
        close: Value,
        volume: Value,
    },
    TickerDetails {
        ticker: Value,
        name: Value,
        market: Value,
        exchange: Value,
        currency: Value,
        description: Value,
        homepage: Value,
        employees: Value,
    },
    News {
        news: Vec<NewsItem>,
    },
    MarketStatus {
        market: Value,
        server_time: Value,
    },
}

/// Python truthiness: null, "", 0, false, [] and {} are falsy.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `d.get(k)`: the value, or null when absent or when `d` isn't an object.
fn get(d: &Value, k: &str) -> Value {
    d.get(k).cloned().unwrap_or(Value::Null)
}

/// Python's `a or b`.
fn or(a: Value, b: Value) -> Value {
    if truthy(&a) { a } else { b }
}

/// `results` as a list; anything that isn't an array counts as empty.
fn rows(body: &Value) -> &[Value] {
    body.get("results").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[])
}

/// Epoch milliseconds to a UTC `YYYY-MM-DD`, or null for a non-number or out-of-range value.
fn date(ms: &Value) -> Value {
    let secs = match (ms.as_i64(), ms.as_f64()) {
        (Some(i), _) => i.div_euclid(1000),
        (None, Some(f)) if (f / 1000.0).is_finite() && (f / 1000.0).abs() < 1e15 => (f / 1000.0).floor() as i64,
        _ => return Value::Null,
    };
    match time::OffsetDateTime::from_unix_timestamp(secs) {
        Ok(t) => {
            let d = t.date();
            Value::String(format!("{:04}-{:02}-{:02}", d.year(), u8::from(d.month()), d.day()))
        }
        Err(_) => Value::Null,
    }
}

pub fn shape_response(tool: Tool, status: u16, body: &Value) -> Shaped {
    if status != 200 {
        let msg = or(or(or(get(body, "error"), get(body, "message")), get(body, "status")), json!("unknown error"));
        let msg = match msg {
            Value::String(s) => s,
            other => other.to_string(),
        };
        return Shaped::Error { error: format!("polygon returned {status}: {msg}") };
    }
    match tool {
        // Aggregates come back HTTP 200 with an empty/short results list (unknown ticker, or a
        // range with no trading days) and an occasional row missing a field: shape, never index.
        Tool::DailyBars => Shaped::Bars {
            bars: rows(body)
                .iter()
                .map(|r| Bar {
                    date: date(&get(r, "t")),
                    open: get(r, "o"),
                    high: get(r, "h"),
                    low: get(r, "l"),
                    close: get(r, "c"),
                    volume: get(r, "v"),
                })
                .collect(),
        },
        Tool::PreviousClose => {
            let Some(r) = rows(body).first() else {
                // An unknown/typo'd ticker is a 200 with no results, not an HTTP error.
                let t = match or(get(body, "ticker"), json!("that ticker")) {
                    Value::String(s) => s,
                    other => other.to_string(),
                };
                return Shaped::Error { error: format!("no data for {t}") };
            };
            Shaped::PreviousClose {
                ticker: or(get(body, "ticker"), get(r, "T")),
                date: date(&get(r, "t")),
                open: get(r, "o"),
                high: get(r, "h"),
                low: get(r, "l"),
                close: get(r, "c"),
                volume: get(r, "v"),
            }
        }
        Tool::TickerDetails => {
            let r = body.get("results").filter(|r| r.is_object()).cloned().unwrap_or(Value::Null);
            Shaped::TickerDetails {
                ticker: get(&r, "ticker"),
                name: get(&r, "name"),
                market: get(&r, "market"),
                exchange: get(&r, "primary_exchange"),
                currency: get(&r, "currency_name"),
                description: get(&r, "description"),
                homepage: get(&r, "homepage_url"),
                employees: get(&r, "total_employees"),
            }
        }
        Tool::TickerNews => Shaped::News {
            news: rows(body)
                .iter()
                .map(|n| NewsItem {
                    title: get(n, "title"),
                    url: get(n, "article_url"),
                    published: get(n, "published_utc"),
                    publisher: get(&get(n, "publisher"), "name"),
                })
                .collect(),
        },
        Tool::MarketStatus => Shaped::MarketStatus { market: get(body, "market"), server_time: get(body, "serverTime") },
    }
}

/// `polygon_daily_bars` arguments (the names agents send, as in `server.py`).
#[derive(Deserialize, JsonSchema, Debug)]
pub struct DailyBarsArgs {
    pub ticker: String,
    pub from_date: String,
    pub to_date: String,
}

/// Arguments for the tools that take only a ticker.
#[derive(Deserialize, JsonSchema, Debug)]
pub struct TickerArgs {
    pub ticker: String,
}

/// `polygon_ticker_news` arguments. `limit` is lenient like pydantic's lax mode: an int, an
/// integral float (`3.0`) or a numeric string (`"3"`); the schema still says integer, default 5.
#[derive(Deserialize, JsonSchema, Debug)]
pub struct TickerNewsArgs {
    pub ticker: String,
    #[serde(default = "default_limit", deserialize_with = "lenient_int")]
    #[schemars(with = "i64")]
    pub limit: i64,
}

fn default_limit() -> i64 {
    5
}

fn lenient_int<'de, D: Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
    use serde::de::Error;
    let v = Value::deserialize(d)?;
    let n = match &v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().filter(|f| f.fract() == 0.0 && f.abs() < 9e15).map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    };
    n.ok_or_else(|| D::Error::custom(format!("limit must be an integer, got {v}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validate_accepts_real_tickers_and_dates() {
        for t in ["AAPL", "BRK.A", "brk-b", "X:BTCUSD", "O:SPY251219C00650000", "I:SPX"] {
            assert_eq!(validate(&ToolCall::PreviousClose { ticker: t.into() }), Ok(()), "{t}");
        }
        let bars = ToolCall::DailyBars { ticker: "AAPL".into(), from: "2026-06-01".into(), to: "2026-06-30".into() };
        assert_eq!(validate(&bars), Ok(()));
        assert_eq!(validate(&ToolCall::MarketStatus), Ok(()));
    }

    #[test]
    fn validate_refuses_path_escapes() {
        // A ticker or date is spliced into the URL path: "../" would reach other Polygon
        // endpoints, including the market status the gateway withholds.
        for t in ["../../v1/marketstatus/now#", "AAPL/prev", "..", "A..B", "", "AA PL", "%2e%2e", "AAPL?x=1", &"A".repeat(33)] {
            assert!(validate(&ToolCall::TickerDetails { ticker: t.into() }).is_err(), "{t:?}");
            assert!(validate(&ToolCall::TickerNews { ticker: t.into(), limit: 5 }).is_err(), "{t:?}");
        }
        for d in ["2026-06-01/../../../v1/marketstatus/now", "2026-6-1", "yesterday", ""] {
            let from_bad = ToolCall::DailyBars { ticker: "AAPL".into(), from: d.into(), to: "2026-06-30".into() };
            let to_bad = ToolCall::DailyBars { ticker: "AAPL".into(), from: "2026-06-01".into(), to: d.into() };
            assert!(validate(&from_bad).is_err(), "{d:?}");
            assert!(validate(&to_bad).is_err(), "{d:?}");
        }
    }

    const BASE: &str = "https://api.polygon.io";

    fn shaped(tool: Tool, status: u16, body: serde_json::Value) -> serde_json::Value {
        serde_json::to_value(shape_response(tool, status, &body)).unwrap()
    }

    #[test]
    fn auth_header_strips_key() {
        assert_eq!(auth_header("abc123\n"), ("Authorization", "Bearer abc123".into()));
        assert_eq!(auth_header("  k "), ("Authorization", "Bearer k".into()));
    }

    #[test]
    fn daily_bars_url() {
        let call = ToolCall::DailyBars { ticker: "AAPL".into(), from: "2026-06-01".into(), to: "2026-06-30".into() };
        let req = build_request(&call, BASE);
        assert_eq!(req.method, "GET");
        assert_eq!(req.url, format!("{BASE}/v2/aggs/ticker/AAPL/range/1/day/2026-06-01/2026-06-30"));
        assert_eq!(req.query, vec![("adjusted", "true".to_string()), ("sort", "asc".to_string())]);
        assert!(req.query.iter().all(|(k, _)| !k.eq_ignore_ascii_case("apikey")));
    }

    #[test]
    fn daily_bars_shape() {
        let got = shaped(Tool::DailyBars, 200, json!({"status":"OK","results":[{"t":0,"o":1,"h":2,"l":0.5,"c":1.5,"v":100}]}));
        assert_eq!(got, json!({"bars":[{"date":"1970-01-01","open":1,"high":2,"low":0.5,"close":1.5,"volume":100}]}));
    }

    #[test]
    fn previous_close_shape() {
        let got = shaped(
            Tool::PreviousClose,
            200,
            json!({"ticker":"AAPL","status":"OK","results":[{"T":"AAPL","t":0,"o":10,"h":13,"l":9,"c":12,"v":1000}]}),
        );
        assert_eq!(got, json!({"ticker":"AAPL","date":"1970-01-01","open":10,"high":13,"low":9,"close":12,"volume":1000}));
    }

    #[test]
    fn ticker_details_shape() {
        let got = shaped(
            Tool::TickerDetails,
            200,
            json!({"status":"OK","results":{
                "ticker":"AAPL","name":"Apple Inc.","market":"stocks",
                "primary_exchange":"XNAS","currency_name":"usd",
                "description":"Maker of iPhones.","homepage_url":"https://apple.com",
                "total_employees":161000}}),
        );
        assert_eq!(
            got,
            json!({"ticker":"AAPL","name":"Apple Inc.","market":"stocks","exchange":"XNAS",
                   "currency":"usd","description":"Maker of iPhones.",
                   "homepage":"https://apple.com","employees":161000})
        );
    }

    #[test]
    fn ticker_news_url_and_shape() {
        let req = build_request(&ToolCall::TickerNews { ticker: "AAPL".into(), limit: 3 }, BASE);
        assert_eq!(req.url, format!("{BASE}/v2/reference/news"));
        assert_eq!(req.query, vec![("ticker", "AAPL".to_string()), ("limit", "3".to_string())]);
        let got = shaped(
            Tool::TickerNews,
            200,
            json!({"status":"OK","results":[
                {"title":"Apple up","article_url":"https://n/1","published_utc":"2026-12-01T00:00:00Z","publisher":{"name":"Wire"}}]}),
        );
        assert_eq!(
            got,
            json!({"news":[{"title":"Apple up","url":"https://n/1","published":"2026-12-01T00:00:00Z","publisher":"Wire"}]})
        );
    }

    #[test]
    fn previous_close_empty_results_is_readable_error() {
        let got = shaped(Tool::PreviousClose, 200, json!({"ticker":"APPL","status":"OK","resultsCount":0,"results":[]}));
        assert_eq!(got, json!({"error":"no data for APPL"}));
        assert!(got.get("date").is_none());
    }

    #[test]
    fn previous_close_missing_results_key_is_readable_error() {
        let got = shaped(Tool::PreviousClose, 200, json!({"ticker":"X","status":"OK"}));
        assert_eq!(got, json!({"error":"no data for X"}));
    }

    #[test]
    fn daily_bars_empty_results_is_empty_not_crash() {
        assert_eq!(shaped(Tool::DailyBars, 200, json!({"status":"OK","results":[]})), json!({"bars":[]}));
    }

    #[test]
    fn daily_bars_row_missing_keys_does_not_crash() {
        let got = shaped(Tool::DailyBars, 200, json!({"status":"OK","results":[{"t":0}]}));
        assert_eq!(got["bars"][0]["date"], "1970-01-01");
        assert!(got["bars"][0]["close"].is_null());
    }

    #[test]
    fn error_is_surfaced() {
        let got = shaped(Tool::DailyBars, 429, json!({"status":"ERROR","error":"exceeded the request limit"}));
        assert_eq!(got, json!({"error":"polygon returned 429: exceeded the request limit"}));
    }

    #[test]
    fn error_message_falls_through_falsy_fields() {
        let e = |status, body| shaped(Tool::PreviousClose, status, body)["error"].clone();
        assert_eq!(e(500, json!({"error":"","message":"boom"})), "polygon returned 500: boom");
        assert_eq!(e(500, json!({})), "polygon returned 500: unknown error");
        assert_eq!(e(403, json!({"status":"NOT_AUTHORIZED"})), "polygon returned 403: NOT_AUTHORIZED");
    }

    #[test]
    fn previous_close_ticker_falls_back_to_row_t() {
        let got = shaped(Tool::PreviousClose, 200, json!({"ticker":"","results":[{"T":"MSFT","t":0}]}));
        assert_eq!(got["ticker"], "MSFT");
        let got = shaped(Tool::PreviousClose, 200, json!({"results":[]}));
        assert_eq!(got, json!({"error":"no data for that ticker"}));
    }

    #[test]
    fn null_results_and_null_publisher_are_lenient() {
        assert_eq!(shaped(Tool::DailyBars, 200, json!({"results":null})), json!({"bars":[]}));
        let got = shaped(Tool::TickerNews, 200, json!({"results":[{"title":"t","publisher":null}]}));
        assert!(got["news"][0]["publisher"].is_null());
        let got = shaped(Tool::TickerDetails, 200, json!({"status":"OK"}));
        assert_eq!(
            got,
            json!({"ticker":null,"name":null,"market":null,"exchange":null,"currency":null,
                   "description":null,"homepage":null,"employees":null})
        );
    }

    #[test]
    fn market_status_shape() {
        let got = shaped(Tool::MarketStatus, 200, json!({"market":"open","serverTime":"T"}));
        assert_eq!(got, json!({"market":"open","server_time":"T"}));
    }

    #[test]
    fn date_uses_utc_and_floors_float_ms() {
        let d = |t| shaped(Tool::DailyBars, 200, json!({"results":[{"t":t}]}))["bars"][0]["date"].clone();
        assert_eq!(d(json!(1796688000000i64)), "2026-12-08");
        assert_eq!(d(json!(86399999.9)), "1970-01-01");
        assert!(d(json!("x")).is_null());
    }

    #[test]
    fn shapes_keep_python_key_order_and_number_types() {
        let s = serde_json::to_string(&shape_response(
            Tool::PreviousClose,
            200,
            &json!({"ticker":"AAPL","results":[{"t":0,"o":1,"h":1,"l":1,"c":1,"v":38083153.0}]}),
        ))
        .unwrap();
        assert!(
            s.starts_with(r#"{"ticker":"AAPL","date":"1970-01-01","open":1,"high":1,"low":1,"close":1,"volume":38083153.0"#),
            "{s}"
        );
    }

    #[test]
    fn parse_body_falls_back_to_error_text() {
        assert_eq!(parse_body("<html>bad gateway</html>"), json!({"error":"<html>bad gateway</html>"}));
        assert_eq!(parse_body("{\"a\":1}"), json!({"a":1}));
    }

    #[test]
    fn parse_body_truncates_on_char_boundary() {
        let got = parse_body(&"é".repeat(300));
        assert_eq!(got["error"].as_str().unwrap().chars().count(), 200);
    }

    #[test]
    fn news_limit_accepts_int_float_and_string() {
        let limit = |v| serde_json::from_value::<TickerNewsArgs>(v).map(|a| a.limit);
        assert_eq!(limit(json!({"ticker":"A"})).unwrap(), 5);
        assert_eq!(limit(json!({"ticker":"A","limit":3})).unwrap(), 3);
        assert_eq!(limit(json!({"ticker":"A","limit":3.0})).unwrap(), 3);
        assert_eq!(limit(json!({"ticker":"A","limit":"3"})).unwrap(), 3);
        assert!(limit(json!({"ticker":"A","limit":"x"})).is_err());
        assert!(limit(json!({"ticker":"A","limit":3.5})).is_err());
    }

    #[test]
    fn news_limit_schema_is_integer_default_5() {
        let schema = serde_json::to_value(rmcp::schemars::schema_for!(TickerNewsArgs)).unwrap();
        assert_eq!(schema["properties"]["limit"]["type"], "integer");
        assert_eq!(schema["properties"]["limit"]["default"], 5);
        assert_eq!(schema["required"], json!(["ticker"]));
    }
}
