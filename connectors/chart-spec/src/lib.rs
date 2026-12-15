//! chart-spec: the `show_chart` chart schema, version 1, and its validation.
//!
//! One source of truth for charts-mcp (which refuses a bad chart before the model moves on) and
//! the desktop app (which re-validates a chart from history before drawing it). Serde only: no
//! GPUI here. With the `schema` feature, [`Chart`] also implements `schemars::JsonSchema`, which
//! charts-mcp uses as its tool's input schema.
//!
//! [`validate`] turns tool-call arguments into a [`Chart`] or a list of errors, each starting
//! with the field it is about (`series[1].points[4]: ...`). Over any cap is an error, never a
//! silent truncation. On success every string is plain text ([`sanitize`]d), and each series'
//! points are sorted by x for drawing when x is a date or a number (categories keep the order
//! given, which is the order to draw them in). The same x twice in one series is an error.

use std::fmt;

use serde::de::{self, SeqAccess, Visitor};
use serde::ser::SerializeSeq;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

#[cfg(test)]
mod tests;

pub const MAX_SERIES: usize = 8;
/// Points across every series of one chart.
pub const MAX_POINTS: usize = 2_000;
pub const MAX_PIE_SLICES: usize = 12;
pub const MAX_TITLE: usize = 80;
pub const MAX_SUBTITLE: usize = 120;
pub const MAX_SERIES_NAME: usize = 40;
pub const MAX_UNIT: usize = 12;
/// An x or y axis label.
pub const AXIS_LABEL_MAX: usize = 40;
/// A category x value (a bar, a pie slice).
pub const CATEGORY_MAX: usize = 40;
/// Dates are accepted from 1900-01-01 to 2100-12-31.
pub const MIN_YEAR: u32 = 1900;
pub const MAX_YEAR: u32 = 2100;
/// Errors listed before the rest are summed up as "... and N more".
pub const MAX_ERRORS: usize = 10;

/// A chart, as the `show_chart` tool takes it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Chart {
    /// The kind of chart. candlestick points are [x, open, high, low, close]; pie takes exactly
    /// one series of categories (one point per slice).
    #[serde(rename = "type")]
    pub chart_type: ChartType,
    /// Plain text, at most 80 characters.
    #[cfg_attr(feature = "schema", schemars(length(max = 80)))]
    pub title: String,
    /// Plain text, at most 120 characters, e.g. "rebased to 100 on 1 Oct".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(length(max = 120)))]
    pub subtitle: Option<String>,
    /// The x axis: what kind of value every point's x is.
    pub x: Axis,
    /// The y axis: label, unit and number format.
    #[serde(default)]
    pub y: YAxis,
    /// 1 to 8 series, at most 2,000 points in total.
    #[cfg_attr(feature = "schema", schemars(length(min = 1, max = 8)))]
    pub series: Vec<Series>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum ChartType {
    Line,
    Area,
    Bar,
    Candlestick,
    Pie,
}

impl ChartType {
    pub fn name(self) -> &'static str {
        match self {
            ChartType::Line => "line",
            ChartType::Area => "area",
            ChartType::Bar => "bar",
            ChartType::Candlestick => "candlestick",
            ChartType::Pie => "pie",
        }
    }
}

/// The x axis.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Axis {
    /// Plain text, at most 40 characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(length(max = 40)))]
    pub label: Option<String>,
    /// date: every x is a "YYYY-MM-DD" string. category: every x is a label string. number:
    /// every x is a number. The same for every series.
    pub kind: XKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum XKind {
    Date,
    Category,
    Number,
}

/// The y axis. Every field is optional.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct YAxis {
    /// Plain text, at most 40 characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(length(max = 40)))]
    pub label: Option<String>,
    /// Plain text, at most 12 characters, e.g. "USD" or "bps".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(length(max = 12)))]
    pub unit: Option<String>,
    /// How values are shown. percent: a value is a fraction, 0.05 is shown as 5%. Default number.
    #[serde(default)]
    pub format: YFormat,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum YFormat {
    #[default]
    Number,
    Percent,
    Currency,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Series {
    /// Plain text, at most 40 characters; shown in the legend.
    #[cfg_attr(feature = "schema", schemars(length(max = 40)))]
    pub name: String,
    /// At least one point. The same x may not appear twice in one series.
    #[cfg_attr(feature = "schema", schemars(length(min = 1)))]
    pub points: Vec<Point>,
}

/// An x value: a date or category string, or a number, as [`Axis::kind`] says.
#[derive(Clone, Debug, PartialEq)]
pub enum XValue {
    Text(String),
    Number(f64),
}

/// One point. In JSON, `[x, y]`, or `[x, open, high, low, close]` for a candlestick chart.
#[derive(Clone, Debug, PartialEq)]
pub enum Point {
    Xy { x: XValue, y: f64 },
    Ohlc { x: XValue, open: f64, high: f64, low: f64, close: f64 },
}

impl Point {
    pub fn x(&self) -> &XValue {
        match self {
            Point::Xy { x, .. } | Point::Ohlc { x, .. } => x,
        }
    }

    /// The y value of an `[x, y]` point; `None` for a candle.
    pub fn y(&self) -> Option<f64> {
        match self {
            Point::Xy { y, .. } => Some(*y),
            Point::Ohlc { .. } => None,
        }
    }

    fn numbers(&self) -> Vec<f64> {
        match *self {
            Point::Xy { y, .. } => vec![y],
            Point::Ohlc { open, high, low, close, .. } => vec![open, high, low, close],
        }
    }
}

impl Chart {
    /// Points across every series.
    pub fn point_count(&self) -> usize {
        self.series.iter().map(|s| s.points.len()).sum()
    }
}

/// Validates tool-call arguments as a chart. On success the chart is sanitized and its points
/// sorted for drawing; otherwise every problem found (at most [`MAX_ERRORS`], then a count),
/// each starting with the field it is about.
pub fn validate(args: &Value) -> Result<Chart, Vec<String>> {
    if !args.is_object() {
        return Err(vec!["the arguments must be one JSON object: the chart".into()]);
    }
    let chart: Chart = serde_path_to_error::deserialize(args).map_err(|e| {
        let path = e.path().to_string();
        let inner = e.into_inner();
        vec![if path == "." { inner.to_string() } else { format!("{path}: {inner}") }]
    })?;
    check(chart)
}

/// The longest id in a chart reference (a conversation or a tool call).
pub const MAX_REF_ID: usize = 64;

/// A chart another agent showed, by reference: `{"ref": {"conversation": ..., "call": ...}}`.
/// `conversation` is that agent's kagent conversation, `call` its `show_chart` call's id; both
/// come from kagent (delegate-mcp's `chart:` lines), and the app loads the chart from that
/// conversation's history only if it is one of the asking conversation's own children.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ChartRef {
    /// The conversation the chart was shown in (from a `chart:` line).
    #[cfg_attr(feature = "schema", schemars(length(min = 1, max = 64), regex(pattern = r"^[A-Za-z0-9_-]+$")))]
    pub conversation: String,
    /// The `show_chart` call's id in that conversation (from a `chart:` line).
    #[cfg_attr(feature = "schema", schemars(length(min = 1, max = 64), regex(pattern = r"^[A-Za-z0-9_-]+$")))]
    pub call: String,
}

/// A `show_chart` call's arguments: the chart itself, or a reference to one.
#[derive(Clone, Debug, PartialEq)]
pub enum ShowChart {
    Chart(Chart),
    Ref(ChartRef),
}

/// Whether `args` is a reference (it has a `ref` key), valid or not.
pub fn is_ref(args: &Value) -> bool {
    args.get("ref").is_some()
}

/// A chart reference id: 1 to [`MAX_REF_ID`] of `[A-Za-z0-9_-]`.
pub fn is_ref_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= MAX_REF_ID && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Validates `{"ref": {"conversation": ..., "call": ...}}`, alone: the shape and the ids only.
pub fn validate_ref(args: &Value) -> Result<ChartRef, Vec<String>> {
    let Some(obj) = args.as_object() else {
        return Err(vec!["the arguments must be one JSON object".into()]);
    };
    let Some(inner) = obj.get("ref") else {
        return Err(vec!["ref: missing".into()]);
    };
    if obj.len() > 1 {
        return Err(vec!["ref: a reference is passed alone, with no chart fields beside it".into()]);
    }
    let r: ChartRef = serde_path_to_error::deserialize(inner).map_err(|e| {
        let path = e.path().to_string();
        let inner = e.into_inner();
        vec![if path == "." { format!("ref: {inner}") } else { format!("ref.{path}: {inner}") }]
    })?;
    let mut errs = Vec::new();
    for (field, id) in [("ref.conversation", &r.conversation), ("ref.call", &r.call)] {
        if !is_ref_id(id) {
            errs.push(format!("{field}: 1 to {MAX_REF_ID} letters, digits, '-' or '_', as the chart: line gives it"));
        }
    }
    if errs.is_empty() { Ok(r) } else { Err(errs) }
}

/// Validates a `show_chart` call: a reference when it has a `ref` key ([`validate_ref`]),
/// otherwise a chart ([`validate`]).
pub fn validate_call(args: &Value) -> Result<ShowChart, Vec<String>> {
    if is_ref(args) { validate_ref(args).map(ShowChart::Ref) } else { validate(args).map(ShowChart::Chart) }
}

/// Checks a chart that is already typed (as [`validate`] does after parsing): sanitizes its
/// strings, enforces the caps and the x kind, sorts points by x for dates and numbers, and
/// refuses the same x twice in one series.
pub fn check(mut chart: Chart) -> Result<Chart, Vec<String>> {
    let mut errs = Vec::new();
    let pie = chart.chart_type == ChartType::Pie;
    let kind = chart.x.kind;

    required_text(&mut errs, "title", &mut chart.title, MAX_TITLE);
    optional_text(&mut errs, "subtitle", &mut chart.subtitle, MAX_SUBTITLE);
    optional_text(&mut errs, "x.label", &mut chart.x.label, AXIS_LABEL_MAX);
    optional_text(&mut errs, "y.label", &mut chart.y.label, AXIS_LABEL_MAX);
    optional_text(&mut errs, "y.unit", &mut chart.y.unit, MAX_UNIT);

    let n = chart.series.len();
    if n == 0 {
        errs.push("series: at least one series is needed".into());
    } else if n > MAX_SERIES {
        errs.push(format!("series: {n} series, at most {MAX_SERIES}"));
    }
    let total = chart.point_count();
    if total > MAX_POINTS {
        errs.push(format!("series: {total} points in total, at most {MAX_POINTS}"));
    }
    if pie {
        if kind != XKind::Category {
            errs.push("x.kind: a pie chart's x.kind is \"category\" (one slice per category)".into());
        }
        if n > 1 {
            errs.push(format!("series: a pie chart has exactly one series, got {n}"));
        }
    }

    for (i, s) in chart.series.iter_mut().enumerate() {
        required_text(&mut errs, &format!("series[{i}].name"), &mut s.name, MAX_SERIES_NAME);
        let field = format!("series[{i}].points");
        if s.points.is_empty() {
            errs.push(format!("{field}: no points"));
            continue;
        }
        if pie && s.points.len() > MAX_PIE_SLICES {
            errs.push(format!("{field}: {} slices, a pie chart has at most {MAX_PIE_SLICES}", s.points.len()));
        }
        let before = errs.len();
        for (j, p) in s.points.iter_mut().enumerate() {
            if let Some(e) = check_point(p, chart.chart_type, kind) {
                errs.push(format!("{field}[{j}]: {e}"));
            }
        }
        if errs.len() > before {
            continue; // order and duplicates only mean something once every point is sound
        }
        if pie && s.points.iter().filter_map(Point::y).sum::<f64>() <= 0.0 {
            errs.push(format!("{field}: a pie chart's values must add up to more than 0"));
        }
        if let Some(dup) = sort_and_find_duplicate(&mut s.points, kind) {
            errs.push(format!("{field}: duplicate x {dup}; each x may appear once in a series"));
        }
    }

    if errs.is_empty() {
        return Ok(chart);
    }
    if errs.len() > MAX_ERRORS {
        let more = errs.len() - MAX_ERRORS;
        errs.truncate(MAX_ERRORS);
        errs.push(format!("... and {more} more"));
    }
    Err(errs)
}

fn required_text(errs: &mut Vec<String>, field: &str, s: &mut String, max: usize) {
    *s = sanitize(s);
    let len = s.chars().count();
    if len == 0 {
        errs.push(format!("{field}: empty"));
    } else if len > max {
        errs.push(format!("{field}: {len} characters, at most {max}"));
    }
}

/// A blank optional string (after sanitizing) becomes `None`.
fn optional_text(errs: &mut Vec<String>, field: &str, s: &mut Option<String>, max: usize) {
    if let Some(t) = s {
        *t = sanitize(t);
        let len = t.chars().count();
        if len == 0 {
            *s = None;
        } else if len > max {
            errs.push(format!("{field}: {len} characters, at most {max}"));
        }
    }
}

/// What is wrong with one point, if anything. Sanitizes a category label in place.
fn check_point(p: &mut Point, chart_type: ChartType, kind: XKind) -> Option<String> {
    match (chart_type, &*p) {
        (ChartType::Candlestick, Point::Xy { .. }) => {
            return Some("a candlestick point is [x, open, high, low, close]".into());
        }
        (t, Point::Ohlc { .. }) if t != ChartType::Candlestick => {
            return Some(format!("a {} chart's point is [x, y]", t.name()));
        }
        _ => {}
    }
    let x = match p {
        Point::Xy { x, .. } | Point::Ohlc { x, .. } => x,
    };
    match (kind, &mut *x) {
        (XKind::Date, XValue::Text(t)) if is_date(t) => {}
        (XKind::Date, other) => {
            return Some(format!(
                "x.kind is date, so x must be a \"YYYY-MM-DD\" date from 1900 to 2100; got {}",
                short(other)
            ));
        }
        (XKind::Category, XValue::Text(t)) => {
            *t = sanitize(t);
            let len = t.chars().count();
            if len == 0 {
                return Some("x.kind is category, so x must be a non-empty label".into());
            }
            if len > CATEGORY_MAX {
                return Some(format!("a category label is at most {CATEGORY_MAX} characters, got {len}"));
            }
        }
        (XKind::Category, other) => {
            return Some(format!("x.kind is category, so x must be a label string; got {}", short(other)));
        }
        (XKind::Number, XValue::Number(n)) if n.is_finite() => {}
        (XKind::Number, other) => {
            return Some(format!("x.kind is number, so x must be a finite number; got {}", short(other)));
        }
    }
    if p.numbers().iter().any(|n| !n.is_finite()) {
        return Some("every value must be a finite number".into());
    }
    match *p {
        Point::Ohlc { open, high, low, close, .. } if high < open.max(close) || low > open.min(close) || low > high => {
            Some("a candle's high must be at least its open and close, and its low at most both".into())
        }
        Point::Xy { y, .. } if chart_type == ChartType::Pie && y < 0.0 => Some("a pie slice can't be negative".into()),
        _ => None,
    }
}

/// Sorts dates and numbers by x (categories keep their order) and returns the first x that
/// appears twice.
fn sort_and_find_duplicate(points: &mut [Point], kind: XKind) -> Option<String> {
    match kind {
        XKind::Category => {
            let mut seen = std::collections::HashSet::new();
            points.iter().map(Point::x).find(|x| !seen.insert(text_of(x))).map(short)
        }
        XKind::Date => {
            points.sort_by(|a, b| text_of(a.x()).cmp(text_of(b.x())));
            points.windows(2).find(|w| w[0].x() == w[1].x()).map(|w| short(w[0].x()))
        }
        XKind::Number => {
            points.sort_by(|a, b| number_of(a.x()).total_cmp(&number_of(b.x())));
            points.windows(2).find(|w| number_of(w[0].x()) == number_of(w[1].x())).map(|w| short(w[0].x()))
        }
    }
}

fn text_of(x: &XValue) -> &str {
    match x {
        XValue::Text(t) => t,
        XValue::Number(_) => "",
    }
}

fn number_of(x: &XValue) -> f64 {
    match x {
        XValue::Number(n) => *n,
        XValue::Text(_) => f64::NAN,
    }
}

/// An x value for an error message, cut to 24 characters.
fn short(x: &XValue) -> String {
    match x {
        XValue::Number(n) => n.to_string(),
        XValue::Text(t) if t.chars().count() > 24 => {
            format!("{:?}", format!("{}...", t.chars().take(24).collect::<String>()))
        }
        XValue::Text(t) => format!("{t:?}"),
    }
}

/// `YYYY-MM-DD` and a real calendar day.
fn is_date(s: &str) -> bool {
    let b = s.as_bytes();
    let shape = b.len() == 10
        && b.iter().enumerate().all(|(i, c)| if i == 4 || i == 7 { *c == b'-' } else { c.is_ascii_digit() });
    if !shape {
        return false;
    }
    let num = |r: std::ops::Range<usize>| s[r].parse::<u32>().unwrap_or(0);
    let (y, m, d) = (num(0..4), num(5..7), num(8..10));
    if !(MIN_YEAR..=MAX_YEAR).contains(&y) {
        return false;
    }
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let days = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    (1..=days).contains(&d)
}

/// Plain text for a label: tab, newline and carriage return become a space; every other control
/// character (C0, DEL, C1), every format character (Cf: bidi controls, zero-width characters,
/// U+2060, U+FEFF, ...) and U+2028/U+2029 are removed; runs of spaces become one space; the ends
/// are trimmed.
pub fn sanitize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pending_space = false;
    for c in s.chars() {
        let c = if matches!(c, '\t' | '\n' | '\r') { ' ' } else { c };
        if !is_plain(c) {
            continue;
        }
        if c == ' ' {
            pending_space = !out.is_empty();
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.push(c);
    }
    out
}

/// Not a control (Cc), format (Cf: bidi controls, zero-width characters, U+2060, U+FEFF, soft
/// hyphen, tags) or line/paragraph separator (Zl, Zp) character.
fn is_plain(c: char) -> bool {
    use unicode_general_category::{GeneralCategory as G, get_general_category};
    !matches!(get_general_category(c), G::Control | G::Format | G::LineSeparator | G::ParagraphSeparator)
}

// --- Point as a JSON array ---

impl Serialize for XValue {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            XValue::Text(t) => s.serialize_str(t),
            XValue::Number(n) => s.serialize_f64(*n),
        }
    }
}

impl Serialize for Point {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let numbers = self.numbers();
        let mut seq = s.serialize_seq(Some(1 + numbers.len()))?;
        seq.serialize_element(self.x())?;
        for n in numbers {
            seq.serialize_element(&n)?;
        }
        seq.end()
    }
}

/// One element of a point array: a string or a number.
enum Elem {
    Text(String),
    Number(f64),
}

impl<'de> Deserialize<'de> for Elem {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Elem, D::Error> {
        struct V;
        impl Visitor<'_> for V {
            type Value = Elem;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a string or a number")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Elem, E> {
                Ok(Elem::Text(v.to_string()))
            }
            fn visit_f64<E: de::Error>(self, v: f64) -> Result<Elem, E> {
                Ok(Elem::Number(v))
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Elem, E> {
                Ok(Elem::Number(v as f64))
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Elem, E> {
                Ok(Elem::Number(v as f64))
            }
        }
        d.deserialize_any(V)
    }
}

const POINT_SHAPE: &str = "a point is [x, y], or [x, open, high, low, close] for a candlestick chart";

impl<'de> Deserialize<'de> for Point {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Point, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Point;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str(POINT_SHAPE)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Point, A::Error> {
                let mut elems = Vec::new();
                while let Some(e) = seq.next_element::<Elem>()? {
                    // Stop reading at one past a candle: the count in the error is enough.
                    if elems.len() > 5 {
                        return Err(de::Error::custom(format!("more than 5 values; {POINT_SHAPE}")));
                    }
                    elems.push(e);
                }
                let mut it = elems.into_iter();
                let x = match it.next() {
                    Some(Elem::Text(t)) => XValue::Text(t),
                    Some(Elem::Number(n)) => XValue::Number(n),
                    None => return Err(de::Error::custom(format!("empty; {POINT_SHAPE}"))),
                };
                let ys = it
                    .map(|e| match e {
                        Elem::Number(n) => Ok(n),
                        Elem::Text(_) => Err(de::Error::custom("values after x must be numbers, not strings")),
                    })
                    .collect::<Result<Vec<f64>, A::Error>>()?;
                match ys[..] {
                    [y] => Ok(Point::Xy { x, y }),
                    [open, high, low, close] => Ok(Point::Ohlc { x, open, high, low, close }),
                    _ => Err(de::Error::custom(format!("{} values; {POINT_SHAPE}", ys.len() + 1))),
                }
            }
        }
        d.deserialize_seq(V)
    }
}

#[cfg(feature = "schema")]
impl schemars::JsonSchema for Point {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "Point".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        // anyOf rather than prefixItems: some clients turn tool schemas into a subset of JSON
        // Schema without tuples, and would then read every element as a number.
        schemars::json_schema!({
            "description": "[x, y], or [x, open, high, low, close] for candlestick. x is a \"YYYY-MM-DD\" string (x.kind date), a label string (category) or a number (number); the other values are numbers.",
            "type": "array",
            "minItems": 2,
            "maxItems": 5,
            "items": {"anyOf": [{"type": "string", "maxLength": 40}, {"type": "number"}]}
        })
    }
}
