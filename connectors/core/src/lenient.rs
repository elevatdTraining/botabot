//! Python-style lenient JSON access. Upstream payloads (Polygon, Graph, Sheets) come with missing,
//! null or oddly typed fields; these never index hard and never panic.

use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};

/// Python truthiness: null, "", 0, false, [] and {} are falsy.
pub fn truthy(v: &Value) -> bool {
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
pub fn get(d: &Value, k: &str) -> Value {
    d.get(k).cloned().unwrap_or(Value::Null)
}

/// Python's `a or b`.
pub fn or(a: Value, b: Value) -> Value {
    if truthy(&a) { a } else { b }
}

/// `results` as a list; anything that isn't an array counts as empty.
pub fn rows(body: &Value) -> &[Value] {
    body.get("results").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[])
}

/// A response body as JSON, or `{"error": <first 200 chars of the text>}` when it isn't JSON
/// (Python's `r.text[:200]`; cut on a char boundary, never mid-character).
pub fn parse_body(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|_| json!({ "error": text.chars().take(200).collect::<String>() }))
}

/// A value as text: a string as itself, anything else as its JSON.
pub fn text(v: Value) -> String {
    match v {
        Value::String(s) => s,
        other => other.to_string(),
    }
}

/// The message in an upstream error body: `error` (a string, or an object's `message`, as Graph
/// sends), else `message`, else `status`, else `unknown error`; at most 200 characters.
pub fn error_message(body: &Value) -> String {
    let error = match get(body, "error") {
        Value::Object(o) => o.get("message").cloned().unwrap_or(Value::Object(o)),
        other => other,
    };
    let msg = text(or(or(or(error, get(body, "message")), get(body, "status")), json!("unknown error")));
    msg.chars().take(200).collect()
}

/// An integer, leniently, like pydantic's lax mode: an int, an integral float (`3.0`) or a numeric
/// string (`"3"`). `None` for anything else.
pub fn int(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => {
            n.as_i64().or_else(|| n.as_f64().filter(|f| f.fract() == 0.0 && f.abs() < 9e15).map(|f| f as i64))
        }
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// A serde `deserialize_with` helper for a lenient integer field; the error says
/// `<name> must be an integer, got <value>`.
pub fn lenient_int_named<'de, D: Deserializer<'de>>(d: D, name: &str) -> Result<i64, D::Error> {
    use serde::de::Error;
    let v = Value::deserialize(d)?;
    int(&v).ok_or_else(|| D::Error::custom(format!("{name} must be an integer, got {v}")))
}

/// [`lenient_int_named`] for a field called `value`.
pub fn lenient_int<'de, D: Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
    lenient_int_named(d, "value")
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn truthy_or_get_rows() {
        for v in [json!(null), json!(""), json!(0), json!(0.0), json!(false), json!([]), json!({})] {
            assert!(!truthy(&v), "{v}");
        }
        assert_eq!(or(json!(""), json!("b")), json!("b"));
        assert_eq!(or(json!("a"), json!("b")), json!("a"));
        assert_eq!(get(&json!([1]), "x"), Value::Null);
        assert!(rows(&json!({"results": null})).is_empty());
        assert_eq!(rows(&json!({"results": [1, 2]})).len(), 2);
    }

    #[test]
    fn error_message_reads_polygon_and_graph_shapes() {
        assert_eq!(error_message(&json!({"error":"","message":"boom"})), "boom");
        assert_eq!(error_message(&json!({})), "unknown error");
        assert_eq!(error_message(&json!({"status":"NOT_AUTHORIZED"})), "NOT_AUTHORIZED");
        let graph = json!({"error":{"code":"ErrorItemNotFound","message":"The specified object was not found."}});
        assert_eq!(error_message(&graph), "The specified object was not found.");
        assert_eq!(error_message(&json!({"error": "x".repeat(300)})).len(), 200);
    }

    #[test]
    fn lenient_int_accepts_int_float_and_string() {
        #[derive(Deserialize)]
        struct A {
            #[serde(deserialize_with = "lenient_int")]
            n: i64,
        }
        let n = |v| serde_json::from_value::<A>(json!({ "n": v })).map(|a| a.n);
        assert_eq!(n(json!(3)).unwrap(), 3);
        assert_eq!(n(json!(3.0)).unwrap(), 3);
        assert_eq!(n(json!(" 3 ")).unwrap(), 3);
        assert!(n(json!("x")).unwrap_err().to_string().contains("value must be an integer, got \"x\""));
        assert!(n(json!(3.5)).is_err());
    }
}
