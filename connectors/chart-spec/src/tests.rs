use super::*;
use serde_json::{Value, json};

fn line(series: Value) -> Value {
    json!({"type": "line", "title": "T", "x": {"kind": "date"}, "series": series})
}

fn dates(n: usize) -> Vec<Value> {
    // n distinct, valid dates from 2000-01-01 onwards (28 days a month keeps every one valid).
    (0..n).map(|i| json!([format!("{:04}-{:02}-{:02}", 2000 + i / 336, i / 28 % 12 + 1, i % 28 + 1), i])).collect()
}

fn errors(v: Value) -> Vec<String> {
    match validate(&v) {
        Ok(c) => panic!("expected errors, got {c:?}"),
        Err(e) => e,
    }
}

fn one_error_mentions(v: Value, field: &str) {
    let e = errors(v);
    assert!(e.iter().any(|m| m.contains(field)), "no error naming {field:?}: {e:?}");
}

#[test]
fn a_minimal_line_chart_validates() {
    let c = validate(&line(json!([{"name": "SPY", "points": [["2026-10-01", 100], ["2026-10-02", 101.5]]}]))).unwrap();
    assert_eq!(c.chart_type, ChartType::Line);
    assert_eq!(c.x.kind, XKind::Date);
    assert_eq!(c.y.format, YFormat::Number);
    assert_eq!(c.series[0].points[1], Point::Xy { x: XValue::Text("2026-10-02".into()), y: 101.5 });
    assert_eq!(c.point_count(), 2);
}

// --- caps: exactly at the limit is fine, one over is an error naming the field ---

#[test]
fn title_cap() {
    let mut v = line(json!([{"name": "a", "points": [[ "2026-01-01", 1]]}]));
    v["title"] = json!("t".repeat(MAX_TITLE));
    assert!(validate(&v).is_ok());
    v["title"] = json!("t".repeat(MAX_TITLE + 1));
    one_error_mentions(v, "title");
}

#[test]
fn title_cap_counts_characters_not_bytes() {
    let mut v = line(json!([{"name": "a", "points": [[ "2026-01-01", 1]]}]));
    v["title"] = json!("é".repeat(MAX_TITLE));
    assert!(validate(&v).is_ok());
}

#[test]
fn subtitle_cap() {
    let mut v = line(json!([{"name": "a", "points": [[ "2026-01-01", 1]]}]));
    v["subtitle"] = json!("s".repeat(MAX_SUBTITLE));
    assert!(validate(&v).is_ok());
    v["subtitle"] = json!("s".repeat(MAX_SUBTITLE + 1));
    one_error_mentions(v, "subtitle");
}

#[test]
fn series_name_cap() {
    let v = line(json!([{"name": "n".repeat(MAX_SERIES_NAME), "points": [[ "2026-01-01", 1]]}]));
    assert!(validate(&v).is_ok());
    let v = line(json!([{"name": "n".repeat(MAX_SERIES_NAME + 1), "points": [[ "2026-01-01", 1]]}]));
    one_error_mentions(v, "series[0].name");
}

#[test]
fn unit_cap() {
    let mut v = line(json!([{"name": "a", "points": [[ "2026-01-01", 1]]}]));
    v["y"] = json!({"unit": "u".repeat(MAX_UNIT)});
    assert!(validate(&v).is_ok());
    v["y"] = json!({"unit": "u".repeat(MAX_UNIT + 1)});
    one_error_mentions(v, "y.unit");
}

#[test]
fn series_count_cap() {
    let s = |n: usize| (0..n).map(|i| json!({"name": format!("s{i}"), "points": [["2026-01-01", 1]]})).collect();
    assert!(validate(&line(Value::Array(s(MAX_SERIES)))).is_ok());
    one_error_mentions(line(Value::Array(s(MAX_SERIES + 1))), "series");
    one_error_mentions(line(json!([])), "series");
}

#[test]
fn total_points_cap() {
    // Split over two series, so the cap is on the total, not per series.
    let half = MAX_POINTS / 2;
    let ok = json!([{"name": "a", "points": dates(half)}, {"name": "b", "points": dates(MAX_POINTS - half)}]);
    assert_eq!(validate(&line(ok)).unwrap().point_count(), MAX_POINTS);
    let over = json!([{"name": "a", "points": dates(half)}, {"name": "b", "points": dates(MAX_POINTS - half + 1)}]);
    let e = errors(line(over));
    assert!(e.iter().any(|m| m.contains("series") && m.contains(&MAX_POINTS.to_string())), "{e:?}");
}

#[test]
fn pie_slice_cap() {
    let pie = |n: usize| {
        let pts: Vec<Value> = (0..n).map(|i| json!([format!("slice {i}"), 1])).collect();
        json!({"type": "pie", "title": "Mix", "x": {"kind": "category"}, "series": [{"name": "w", "points": pts}]})
    };
    assert!(validate(&pie(MAX_PIE_SLICES)).is_ok());
    one_error_mentions(pie(MAX_PIE_SLICES + 1), "series[0].points");
}

#[test]
fn pie_has_one_series_of_categories_with_positive_total() {
    let p = |series: Value, kind: &str| json!({"type": "pie", "title": "P", "x": {"kind": kind}, "series": series});
    let one = json!([{"name": "a", "points": [["x", 1], ["y", 0]]}]);
    assert!(validate(&p(one.clone(), "category")).is_ok());
    one_error_mentions(p(one, "number"), "x.kind");
    one_error_mentions(
        p(json!([{"name": "a", "points": [["x", 1]]}, {"name": "b", "points": [["x", 1]]}]), "category"),
        "series",
    );
    one_error_mentions(p(json!([{"name": "a", "points": [["x", -1], ["y", 2]]}]), "category"), "series[0].points[0]");
    one_error_mentions(p(json!([{"name": "a", "points": [["x", 0]]}]), "category"), "series[0].points");
}

// --- candlestick tuples ---

#[test]
fn candlestick_tuples_are_five_long() {
    let c = |pts: Value| json!({"type": "candlestick", "title": "C", "x": {"kind": "date"}, "series": [{"name": "SPY", "points": pts}]});
    let ok = validate(&c(json!([["2026-10-01", 10, 12, 9, 11]]))).unwrap();
    assert_eq!(
        ok.series[0].points[0],
        Point::Ohlc { x: XValue::Text("2026-10-01".into()), open: 10.0, high: 12.0, low: 9.0, close: 11.0 }
    );
    one_error_mentions(c(json!([["2026-10-01", 10]])), "series[0].points[0]");
    one_error_mentions(c(json!([["2026-10-01", 10, 12, 9]])), "series[0].points[0]");
    one_error_mentions(c(json!([["2026-10-01", 10, 12, 9, 11, 5]])), "series[0].points[0]");
    // high below the open, or low above the close: the candle would lie.
    one_error_mentions(c(json!([["2026-10-01", 10, 9, 8, 9.5]])), "series[0].points[0]");
    one_error_mentions(c(json!([["2026-10-01", 10, 12, 10.5, 11]])), "series[0].points[0]");
}

#[test]
fn other_types_take_pairs() {
    one_error_mentions(line(json!([{"name": "a", "points": [["2026-10-01", 10, 12, 9, 11]]}])), "series[0].points[0]");
}

// --- Review Focus ---

#[test]
fn rf1_one_point_and_all_equal_values_validate() {
    let c = validate(&line(json!([{"name": "a", "points": [["2026-10-01", 5]]}]))).unwrap();
    assert_eq!(c.point_count(), 1);
    let c =
        validate(&line(json!([{"name": "a", "points": [["2026-10-01", 5], ["2026-10-02", 5], ["2026-10-03", 5]]}])))
            .unwrap();
    assert_eq!(c.point_count(), 3);
}

#[test]
fn rf2_dates_out_of_order_are_sorted() {
    let c =
        validate(&line(json!([{"name": "a", "points": [["2026-10-03", 3], ["2026-10-01", 1], ["2026-10-02", 2]]}])))
            .unwrap();
    let xs: Vec<&XValue> = c.series[0].points.iter().map(Point::x).collect();
    let want = ["2026-10-01", "2026-10-02", "2026-10-03"].map(|d| XValue::Text(d.into()));
    assert_eq!(xs, want.iter().collect::<Vec<_>>());
    let ys: Vec<f64> = c.series[0].points.iter().map(|p| p.y().unwrap()).collect();
    assert_eq!(ys, [1.0, 2.0, 3.0]);
}

#[test]
fn rf2_numbers_are_sorted_and_categories_keep_their_order() {
    let n = json!({"type": "line", "title": "T", "x": {"kind": "number"}, "series": [{"name": "a", "points": [[3, 0], [-1, 0], [2.5, 0]]}]});
    let xs: Vec<XValue> = validate(&n).unwrap().series[0].points.iter().map(|p| p.x().clone()).collect();
    assert_eq!(xs, [XValue::Number(-1.0), XValue::Number(2.5), XValue::Number(3.0)]);
    let b = json!({"type": "bar", "title": "T", "x": {"kind": "category"}, "series": [{"name": "a", "points": [["Mar", 1], ["Jan", 2], ["Feb", 3]]}]});
    let xs: Vec<XValue> = validate(&b).unwrap().series[0].points.iter().map(|p| p.x().clone()).collect();
    assert_eq!(xs, ["Mar", "Jan", "Feb"].map(|s| XValue::Text(s.into())));
}

#[test]
fn rf2_duplicate_x_in_one_series_is_an_error() {
    let e = errors(line(json!([{"name": "a", "points": [["2026-10-01", 1], ["2026-10-02", 2], ["2026-10-01", 3]]}])));
    assert!(e.iter().any(|m| m.contains("series[0].points") && m.contains("duplicate")), "{e:?}");
    let b = json!({"type": "bar", "title": "T", "x": {"kind": "category"}, "series": [{"name": "a", "points": [["A", 1], ["A", 2]]}]});
    one_error_mentions(b, "duplicate");
    let n = json!({"type": "line", "title": "T", "x": {"kind": "number"}, "series": [{"name": "a", "points": [[1, 1], [1.0, 2]]}]});
    one_error_mentions(n, "duplicate");
    // The same x in two different series is fine.
    assert!(
        validate(&line(
            json!([{"name": "a", "points": [["2026-10-01", 1]]}, {"name": "b", "points": [["2026-10-01", 2]]}])
        ))
        .is_ok()
    );
}

#[test]
fn rf2_bad_dates_are_errors() {
    for d in ["2026-13-01", "2026-02-30", "2025-02-29", "2026-1-01", "01/10/2026", "2026-10-01T00:00:00Z", ""] {
        one_error_mentions(line(json!([{"name": "a", "points": [[d, 1]]}])), "series[0].points[0]");
    }
    assert!(validate(&line(json!([{"name": "a", "points": [["2024-02-29", 1]]}]))).is_ok(), "leap day");
}

#[test]
fn rf3_negative_values_on_bar_and_area_and_percent_as_fraction() {
    for t in ["bar", "area"] {
        let v = json!({"type": t, "title": "Returns", "x": {"kind": "category"}, "y": {"format": "percent"},
                       "series": [{"name": "r", "points": [["Q1", -0.05], ["Q2", 0.05], ["Q3", 5]]}]});
        let c = validate(&v).unwrap();
        assert_eq!(c.y.format, YFormat::Percent);
        // Values are kept as given: 0.05 is 5%, 5 is 500%. Nothing is rescaled.
        let ys: Vec<f64> = c.series[0].points.iter().map(|p| p.y().unwrap()).collect();
        assert_eq!(ys, [-0.05, 0.05, 5.0]);
    }
}

#[test]
fn rf5_mixed_x_kinds_across_series_is_an_error() {
    let e = errors(line(json!([
        {"name": "a", "points": [["2026-10-01", 1]]},
        {"name": "b", "points": [["Q1", 1]]},
        {"name": "c", "points": [[3, 1]]}
    ])));
    assert!(e.iter().any(|m| m.starts_with("series[1].points[0]")), "{e:?}");
    assert!(e.iter().any(|m| m.starts_with("series[2].points[0]")), "{e:?}");
    assert!(!e.iter().any(|m| m.starts_with("series[0]")), "{e:?}");
    let cat =
        json!({"type": "bar", "title": "T", "x": {"kind": "category"}, "series": [{"name": "a", "points": [[1, 1]]}]});
    one_error_mentions(cat, "series[0].points[0]");
}

// --- structure and numbers ---

#[test]
fn structural_errors_name_the_field() {
    one_error_mentions(json!([]), "object");
    one_error_mentions(json!({"title": "T", "x": {"kind": "date"}, "series": []}), "type");
    one_error_mentions(line(json!([{"name": "a", "points": [["2026-10-01", "1"]]}])), "series[0].points[0]");
    one_error_mentions(line(json!([{"name": "a", "points": [["2026-10-01", null]]}])), "series[0].points[0]");
    let mut v = line(json!([{"name": "a", "points": [["2026-10-01", 1]]}]));
    v["type"] = json!("scatter");
    one_error_mentions(v.clone(), "type");
    v["type"] = json!("line");
    v["y"] = json!({"format": "dollars"});
    one_error_mentions(v.clone(), "y.format");
    v["y"] = json!({});
    v["colour"] = json!("red");
    one_error_mentions(v, "colour");
}

#[test]
fn empty_series_and_blank_names_are_errors() {
    one_error_mentions(line(json!([{"name": "a", "points": []}])), "series[0].points");
    one_error_mentions(line(json!([{"name": " \u{202e} ", "points": [["2026-10-01", 1]]}])), "series[0].name");
    let mut v = line(json!([{"name": "a", "points": [["2026-10-01", 1]]}]));
    v["title"] = json!("\u{0007}");
    one_error_mentions(v, "title");
}

#[test]
fn numbers_must_be_finite() {
    // JSON can't carry NaN or infinity, and a number too big for f64 is refused when parsed;
    // the check still runs for a Chart built in code.
    let mut c = validate(&line(json!([{"name": "a", "points": [["2026-10-01", 1]]}]))).unwrap();
    c.series[0].points[0] = Point::Xy { x: XValue::Text("2026-10-01".into()), y: f64::NAN };
    let e = check(c).unwrap_err();
    assert!(e[0].starts_with("series[0].points[0]"), "{e:?}");
    assert!(serde_json::from_str::<Value>(r#"{"y": 1e400}"#).is_err());
}

#[test]
fn errors_are_capped() {
    let pts: Vec<Value> = (0..50).map(|_| json!(["bad", 1])).collect();
    let e = errors(line(json!([{"name": "a", "points": pts}])));
    assert_eq!(e.len(), MAX_ERRORS + 1);
    assert!(e.last().unwrap().contains("more"), "{e:?}");
}

#[test]
fn strings_are_sanitized_in_the_result() {
    let v = json!({"type": "bar", "title": "Q\u{202e}3\u{0000} sales\n", "subtitle": "\u{2066}a\tb\u{2069}",
                   "x": {"kind": "category", "label": "\u{0085}Quarter"}, "y": {"unit": "\u{200f}$", "label": "  "},
                   "series": [{"name": "A\u{001b}[31m", "points": [["Q\u{200e}1", 1]]}]});
    let c = validate(&v).unwrap();
    assert_eq!(c.title, "Q3 sales");
    assert_eq!(c.subtitle.as_deref(), Some("a b"));
    assert_eq!(c.x.label.as_deref(), Some("Quarter"));
    assert_eq!(c.y.unit.as_deref(), Some("$"));
    assert_eq!(c.y.label, None, "blank after sanitizing is no label");
    assert_eq!(c.series[0].name, "A[31m");
    assert_eq!(c.series[0].points[0].x(), &XValue::Text("Q1".into()));
}

#[test]
fn sanitize_strips_c0_c1_and_bidi() {
    assert_eq!(sanitize("plain"), "plain");
    let c0: String = (0u32..0x20).chain([0x7f]).filter_map(char::from_u32).collect();
    let c1: String = (0x80u32..0xa0).filter_map(char::from_u32).collect();
    // Tab, newline and carriage return become a space; every other control character goes.
    assert_eq!(sanitize(&format!("a{c0}b{c1}c")), "a bc");
    assert_eq!(sanitize("two\r\nlines"), "two lines");
    let bidi = "\u{061c}\u{200e}\u{200f}\u{202a}\u{202b}\u{202c}\u{202d}\u{202e}\u{2066}\u{2067}\u{2068}\u{2069}";
    assert_eq!(sanitize(&format!("x{bidi}y")), "xy");
    assert_eq!(sanitize("  é 漢字 📈 "), "é 漢字 📈");
}

#[test]
fn chart_round_trips_through_json() {
    let v = json!({"type": "candlestick", "title": "T", "x": {"kind": "date"}, "y": {"format": "currency", "unit": "USD"},
                   "series": [{"name": "SPY", "points": [["2026-10-01", 1, 2, 0.5, 1.5]]}]});
    let c = validate(&v).unwrap();
    let back = serde_json::to_value(&c).unwrap();
    assert_eq!(validate(&back).unwrap(), c);
    assert_eq!(back["series"][0]["points"][0], json!(["2026-10-01", 1.0, 2.0, 0.5, 1.5]));
}

#[cfg(feature = "schema")]
#[test]
fn schema_carries_the_caps() {
    let s = serde_json::to_value(schemars::schema_for!(Chart)).unwrap();
    assert_eq!(s["type"], "object");
    assert_eq!(s["additionalProperties"], false);
    assert_eq!(s["properties"]["title"]["maxLength"], MAX_TITLE);
    let mut req: Vec<String> = serde_json::from_value(s["required"].clone()).unwrap();
    req.sort();
    assert_eq!(req, ["series", "title", "type", "x"]);
    assert_eq!(s["properties"]["series"]["maxItems"], MAX_SERIES);
    assert_eq!(s["$defs"]["Series"]["properties"]["points"]["minItems"], 1);
    let text = s.to_string();
    for t in ["line", "area", "bar", "candlestick", "pie", "percent", "currency", "category"] {
        assert!(text.contains(&format!("\"{t}\"")), "{t} missing from {text}");
    }
}

// --- fix round 1: axis label and category caps, strict plain text, year range ---

#[test]
fn axis_label_caps() {
    for (axis, field) in [("x", "x.label"), ("y", "y.label")] {
        let mut v = line(json!([{"name": "a", "points": [["2026-01-01", 1]]}]));
        v[axis]["label"] = json!("l".repeat(AXIS_LABEL_MAX));
        assert!(validate(&v).is_ok(), "{field} at the limit");
        v[axis]["label"] = json!("l".repeat(AXIS_LABEL_MAX + 1));
        one_error_mentions(v, field);
    }
}

#[test]
fn category_cap() {
    let bar = |label: String| json!({"type": "bar", "title": "T", "x": {"kind": "category"}, "series": [{"name": "a", "points": [[label, 1]]}]});
    let c = validate(&bar("c".repeat(CATEGORY_MAX))).unwrap();
    assert_eq!(c.series[0].points[0].x(), &XValue::Text("c".repeat(CATEGORY_MAX)), "never truncated");
    let e = errors(bar("c".repeat(CATEGORY_MAX + 1)));
    assert!(e.iter().any(|m| m.starts_with("series[0].points[0]") && m.contains("at most 40")), "{e:?}");
}

#[test]
fn sanitize_strips_format_and_line_separators() {
    // Cf: zero-width space/joiners, word joiner, BOM, soft hyphen; Zl and Zp.
    assert_eq!(sanitize("a\u{200b}b\u{200c}c\u{200d}d\u{2060}e\u{feff}f\u{00ad}g"), "abcdefg");
    assert_eq!(sanitize("one\u{2028}two\u{2029}three"), "onetwothree");
    assert_eq!(sanitize("\u{e0041}tag"), "tag");
}

#[test]
fn years_are_1900_to_2100() {
    for d in ["1900-01-01", "2100-12-31"] {
        assert!(validate(&line(json!([{"name": "a", "points": [[d, 1]]}]))).is_ok(), "{d}");
    }
    for d in ["1899-12-31", "2101-01-01", "0000-01-01", "9999-12-31"] {
        one_error_mentions(line(json!([{"name": "a", "points": [[d, 1]]}])), "series[0].points[0]");
    }
}

#[cfg(feature = "schema")]
#[test]
fn schema_carries_the_label_caps() {
    let s = serde_json::to_value(schemars::schema_for!(Chart)).unwrap();
    assert_eq!(s["$defs"]["Axis"]["properties"]["label"]["maxLength"], AXIS_LABEL_MAX);
    assert_eq!(s["$defs"]["YAxis"]["properties"]["label"]["maxLength"], AXIS_LABEL_MAX);
    assert_eq!(s["$defs"]["Point"]["items"]["anyOf"][0]["maxLength"], CATEGORY_MAX);
}

// --- references to a chart another agent showed (`{"ref": {...}}`) ---

#[test]
fn a_ref_is_read_alone() {
    let v = json!({"ref": {"conversation": "01a27b05-c060-788b-ba56-205b33287772", "call": "toolu_014TfooxT7kVfMCHf7Gtz8Jw"}});
    assert!(is_ref(&v));
    let r = validate_ref(&v).unwrap();
    assert_eq!(r.conversation, "01a27b05-c060-788b-ba56-205b33287772");
    assert_eq!(r.call, "toolu_014TfooxT7kVfMCHf7Gtz8Jw");
    assert_eq!(validate_call(&v), Ok(ShowChart::Ref(r)));
}

#[test]
fn a_chart_is_not_a_ref() {
    let v = line(json!([{"name": "a", "points": [["2026-01-01", 1]]}]));
    assert!(!is_ref(&v));
    assert!(matches!(validate_call(&v), Ok(ShowChart::Chart(_))));
    assert!(validate_ref(&v).is_err());
}

#[test]
fn ref_ids_are_short_plain_ids() {
    let ok = "a".repeat(MAX_REF_ID);
    let r = |conversation: &str, call: &str| json!({"ref": {"conversation": conversation, "call": call}});
    assert!(validate_ref(&r(&ok, "c_1-x")).is_ok());
    for (bad, field) in [
        (r(&"a".repeat(MAX_REF_ID + 1), "c"), "ref.conversation"),
        (r("", "c"), "ref.conversation"),
        (r("c", ""), "ref.call"),
        (r("../etc", "c"), "ref.conversation"),
        (r("c", "a b"), "ref.call"),
        (r("c", "x\u{202e}"), "ref.call"),
        (r("c", "é"), "ref.call"),
    ] {
        let e = validate_ref(&bad).unwrap_err();
        assert!(e.iter().any(|m| m.starts_with(field)), "{bad}: {e:?}");
        assert!(validate_call(&bad).is_err());
    }
}

#[test]
fn a_ref_has_nothing_else() {
    let both = json!({"ref": {"conversation": "c", "call": "k"}, "title": "T"});
    let e = validate_call(&both).unwrap_err();
    assert!(e[0].contains("ref"), "{e:?}");
    let extra = json!({"ref": {"conversation": "c", "call": "k", "agent": "kagent/forge"}});
    assert!(validate_ref(&extra).is_err());
    for shape in
        [json!({"ref": "c/k"}), json!({"ref": {"conversation": "c"}}), json!({"ref": {"conversation": 1, "call": "k"}})]
    {
        assert!(validate_ref(&shape).is_err(), "{shape}");
    }
}
