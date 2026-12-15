//! `show_chart` tool steps, drawn as native charts.
//!
//! The assistant's `show_chart` call carries the chart (schema v1, `connectors/chart-spec`). The
//! app re-validates it with the same rules as charts-mcp and turns it into a [`ChartStep`]: what to
//! draw, already laid out (one row per x, values per series, the y range), or, when it can't be
//! drawn, the reasons and a table of whatever values the call had. The model is plain data, built
//! off the UI thread with the rest of a transcript; [`render`] draws it with
//! `gpui_component::chart`. Everything in a chart is plain text.

use std::collections::HashMap;
use std::sync::Arc;

use chart_spec::{Chart, ChartType, Point, XKind, XValue, YFormat};
use gpui::{AnyElement, App, Hsla, SharedString, Window, div, prelude::*, px};
use gpui_component::chart::{AreaChart, BarChart, CandlestickChart, LineChart, PieChart};
use serde_json::Value;

use crate::theme;

/// The drawn chart's height: the plot and its x labels.
const PLOT_HEIGHT: f32 = 280.;
/// Most rows a fallback table lists; the rest are counted, never dropped silently.
const TABLE_ROWS: usize = 200;
/// Longest x label on an axis (the tooltip has it whole).
const AXIS_TEXT: usize = 14;
/// How many x labels a line or area chart prints along its axis.
const X_TICKS: usize = 6;

/// Whether a tool is `show_chart`, whatever MCP server prefix it carries
/// (`mcp__charts__show_chart`, `charts_show_chart`).
pub fn is_show_chart(name: &str) -> bool {
    name.ends_with("show_chart")
}

/// A `show_chart` step: the chart to draw, or why it can't be.
#[derive(Clone, Debug, PartialEq)]
pub enum ChartStep {
    Drawn(Drawn),
    Fallback(Fallback),
}

/// A chart ready to draw.
#[derive(Clone, Debug, PartialEq)]
pub struct Drawn {
    pub title: String,
    pub subtitle: Option<String>,
    pub x_label: Option<String>,
    /// The y label with its unit, e.g. "Price (USD)".
    pub y_label: Option<String>,
    pub fmt: Fmt,
    /// The series' names, in the order given (the legend and the colours).
    pub series: Vec<String>,
    pub plot: Plot,
}

/// How values read: the y axis's format and unit.
#[derive(Clone, Debug, PartialEq)]
pub struct Fmt {
    pub format: YFormat,
    pub unit: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Plot {
    /// Line or area: one row per x across every series, the y range pinned (never empty).
    Lines { area: bool, rows: Vec<Row>, domain: (f64, f64) },
    /// Bars grouped by category, one per series that has the category.
    Bars { categories: Vec<XLabel>, bars: Vec<Bar> },
    /// One candlestick chart per series.
    Candles(Vec<CandleSeries>),
    Pie { slices: Vec<Slice>, total: f64 },
}

/// An x value as the chart shows it: short on the axis, whole in the tooltip.
#[derive(Clone, Debug, PartialEq)]
pub struct XLabel {
    pub axis: SharedString,
    pub full: SharedString,
}

/// One x of a line or area chart.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub x: XLabel,
    /// Each series' value here; None where a series has no point at this x.
    pub values: Vec<Option<f64>>,
    /// What's drawn: the value, or between a series' neighbours where it has none.
    pub drawn: Vec<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Bar {
    pub category: usize,
    pub series: usize,
    pub value: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CandleSeries {
    pub name: String,
    pub candles: Vec<Candle>,
    /// Every value the same: no range for candles to stand in, so it's drawn as a level line.
    pub flat: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Candle {
    pub x: XLabel,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Slice {
    pub name: SharedString,
    pub value: f64,
}

/// A chart that can't be drawn: what's wrong, and the values the call carried.
#[derive(Clone, Debug, PartialEq)]
pub struct Fallback {
    pub title: Option<String>,
    pub reasons: Vec<String>,
    pub table: Table,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Table {
    pub headers: Vec<String>,
    pub rows: Vec<Vec<String>>,
    /// Rows the call had past [`TABLE_ROWS`].
    pub more: usize,
}

/// The step for a `show_chart` call's arguments. Arguments that were cut or aren't JSON (a
/// history kagent stored as text) are read as text first; nothing here panics.
pub fn model(args: &Value) -> ChartStep {
    let parsed;
    let args = match args {
        Value::String(s) => match serde_json::from_str::<Value>(s) {
            Ok(v) => {
                parsed = v;
                &parsed
            }
            Err(_) => return fallback(args, vec!["the chart's data was cut off or isn't JSON".into()]),
        },
        other => other,
    };
    match chart_spec::validate(args) {
        Ok(chart) => match layout(&chart) {
            Ok(drawn) => ChartStep::Drawn(drawn),
            Err(why) => fallback(args, vec![why]),
        },
        Err(errors) => fallback(args, errors),
    }
}

fn fallback(args: &Value, reasons: Vec<String>) -> ChartStep {
    let title = args
        .get("title")
        .and_then(Value::as_str)
        .map(|t| ellipsize(&chart_spec::sanitize(t), chart_spec::MAX_TITLE))
        .filter(|t| !t.is_empty());
    ChartStep::Fallback(Fallback { title, reasons, table: table(args) })
}

/// The values a call carried, whatever shape they're in: one row per point, its series first.
fn table(args: &Value) -> Table {
    let mut out = Table::default();
    let Some(series) = args.get("series").and_then(Value::as_array) else { return out };
    let mut widest = 0;
    for s in series {
        let name = s.get("name").and_then(Value::as_str).map(|n| ellipsize(&chart_spec::sanitize(n), 40)).unwrap_or_default();
        for p in s.get("points").and_then(Value::as_array).into_iter().flatten() {
            if out.rows.len() >= TABLE_ROWS {
                out.more += 1;
                continue;
            }
            let cells: Vec<String> = match p {
                Value::Array(cells) => cells.iter().map(cell).collect(),
                other => vec![cell(other)],
            };
            widest = widest.max(cells.len());
            out.rows.push(std::iter::once(name.clone()).chain(cells).collect());
        }
    }
    let names: &[&str] = if widest >= 4 { &["x", "open", "high", "low", "close"] } else { &["x", "y"] };
    out.headers = std::iter::once("Series").chain(names.iter().copied()).map(str::to_owned).collect();
    out.headers.resize(out.headers.len().max(widest + 1), String::new());
    for row in &mut out.rows {
        row.resize(out.headers.len(), String::new());
    }
    out
}

fn cell(v: &Value) -> String {
    match v {
        Value::String(s) => ellipsize(&chart_spec::sanitize(s), 40),
        Value::Number(n) => n.as_f64().map(|f| plain(f, 0, 6)).unwrap_or_else(|| n.to_string()),
        Value::Null => String::new(),
        _ => "?".into(),
    }
}

/// A valid chart, laid out for drawing; Err when its series can't share one axis.
fn layout(chart: &Chart) -> Result<Drawn, String> {
    let fmt = Fmt { format: chart.y.format, unit: chart.y.unit.clone() };
    let years = distinct_years(chart);
    let x_label = |x: &XValue| label_x(x, chart.x.kind, years > 1);
    let plot = match chart.chart_type {
        ChartType::Line | ChartType::Area => {
            let area = chart.chart_type == ChartType::Area;
            let (xs, keys) = union_x(chart);
            let mut rows: Vec<Row> = xs.iter().map(|x| Row { x: x_label(x), values: vec![None; chart.series.len()], drawn: Vec::new() }).collect();
            for (si, s) in chart.series.iter().enumerate() {
                for p in &s.points {
                    rows[keys[&x_key(p.x())]].values[si] = p.y();
                }
            }
            for si in 0..chart.series.len() {
                let column: Vec<Option<f64>> = rows.iter().map(|r| r.values[si]).collect();
                let drawn = fill_gaps(&column).ok_or_else(|| {
                    "the series don't cover the same range of x, so they can't share one axis".to_owned()
                })?;
                for (r, v) in rows.iter_mut().zip(drawn) {
                    r.drawn.push(v);
                }
            }
            let domain = y_domain(rows.iter().flat_map(|r| r.drawn.iter().copied()), area)?;
            Plot::Lines { area, rows, domain }
        }
        ChartType::Bar => {
            let (xs, keys) = union_x(chart);
            let categories = xs.iter().map(x_label).collect();
            let mut bars = Vec::new();
            for (si, s) in chart.series.iter().enumerate() {
                for p in &s.points {
                    bars.push(Bar { category: keys[&x_key(p.x())], series: si, value: p.y().unwrap_or_default() });
                }
            }
            // Grouped by category (in the order given), then series.
            bars.sort_by_key(|b| (b.category, b.series));
            Plot::Bars { categories, bars }
        }
        ChartType::Candlestick => Plot::Candles(
            chart
                .series
                .iter()
                .map(|s| {
                    let candles: Vec<Candle> = s
                        .points
                        .iter()
                        .filter_map(|p| match p {
                            Point::Ohlc { x, open, high, low, close } => {
                                Some(Candle { x: x_label(x), open: *open, high: *high, low: *low, close: *close })
                            }
                            Point::Xy { .. } => None,
                        })
                        .collect();
                    let flat = candles.iter().all(|c| c.high == c.low && candles.first().is_some_and(|f| f.high == c.high));
                    CandleSeries { name: s.name.clone(), candles, flat }
                })
                .collect(),
        ),
        ChartType::Pie => {
            let slices: Vec<Slice> = chart.series[0]
                .points
                .iter()
                .map(|p| Slice { name: x_label(p.x()).full, value: p.y().unwrap_or_default() })
                .collect();
            let total = slices.iter().map(|s| s.value).sum();
            Plot::Pie { slices, total }
        }
    };
    let y_label = match (&chart.y.label, &chart.y.unit) {
        (Some(l), Some(u)) => Some(format!("{l} ({u})")),
        (Some(l), None) => Some(l.clone()),
        (None, Some(u)) => Some(u.clone()),
        (None, None) => None,
    };
    Ok(Drawn {
        title: chart.title.clone(),
        subtitle: chart.subtitle.clone(),
        x_label: chart.x.label.clone(),
        y_label,
        fmt,
        series: chart.series.iter().map(|s| s.name.clone()).collect(),
        plot,
    })
}

/// One key per x: `1` and `1.0` are the same number.
fn x_key(x: &XValue) -> String {
    match x {
        XValue::Text(s) => format!("t:{s}"),
        XValue::Number(n) => format!("n:{}", if *n == 0.0 { 0.0 } else { *n }),
    }
}

/// Every x of every series, once: dates and numbers in order (each series is already sorted),
/// categories in the order they first appear.
fn union_x(chart: &Chart) -> (Vec<XValue>, HashMap<String, usize>) {
    let mut xs: Vec<XValue> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for s in &chart.series {
        for p in &s.points {
            if seen.insert(x_key(p.x())) {
                xs.push(p.x().clone());
            }
        }
    }
    match chart.x.kind {
        XKind::Date => xs.sort_by(|a, b| text(a).cmp(text(b))),
        XKind::Number => xs.sort_by(|a, b| num(a).total_cmp(&num(b))),
        XKind::Category => {}
    }
    let keys = xs.iter().enumerate().map(|(i, x)| (x_key(x), i)).collect();
    (xs, keys)
}

fn text(x: &XValue) -> &str {
    match x {
        XValue::Text(s) => s,
        XValue::Number(_) => "",
    }
}

fn num(x: &XValue) -> f64 {
    match x {
        XValue::Number(n) => *n,
        XValue::Text(_) => 0.0,
    }
}

/// A series' values with its gaps drawn straight between its neighbours. None when it starts
/// late or ends early: a line can't be drawn where the series has no data at all.
fn fill_gaps(column: &[Option<f64>]) -> Option<Vec<f64>> {
    column.first()?.as_ref()?;
    column.last()?.as_ref()?;
    let mut out = Vec::with_capacity(column.len());
    let mut prev = 0;
    for (i, v) in column.iter().enumerate() {
        match v {
            Some(v) => {
                out.push(*v);
                prev = i;
            }
            None => {
                let next = (i..column.len()).find(|&j| column[j].is_some())?;
                let (a, b) = (column[prev]?, column[next]?);
                out.push(a + (b - a) * (i - prev) as f64 / (next - prev) as f64);
            }
        }
    }
    Some(out)
}

/// The y range a line or area chart is pinned to: the data's, a little wider, from zero for
/// areas. Never empty (one point, or every value the same, still has a range to draw in).
pub fn y_domain(values: impl IntoIterator<Item = f64>, include_zero: bool) -> Result<(f64, f64), String> {
    let (mut lo, mut hi) = values.into_iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| (lo.min(v), hi.max(v)));
    if lo > hi {
        return Err("the chart has no values".into());
    }
    if include_zero {
        lo = lo.min(0.0);
        hi = hi.max(0.0);
    }
    let span = hi - lo;
    if !span.is_finite() {
        return Err("the values are too large to draw".into());
    }
    let pad = if span == 0.0 { (hi.abs() * 0.05).max(1.0) } else { span * 0.05 };
    let lo = if include_zero && lo == 0.0 { 0.0 } else { lo - pad };
    let hi = if include_zero && hi == 0.0 && lo < 0.0 { 0.0 } else { hi + pad };
    Ok((lo, hi))
}

fn distinct_years(chart: &Chart) -> usize {
    if chart.x.kind != XKind::Date {
        return 0;
    }
    let years: std::collections::HashSet<&str> =
        chart.series.iter().flat_map(|s| &s.points).filter_map(|p| text(p.x()).get(..4)).collect();
    years.len()
}

const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

fn label_x(x: &XValue, kind: XKind, many_years: bool) -> XLabel {
    match (x, kind) {
        (XValue::Text(s), XKind::Date) => {
            let parts: Vec<u32> = s.split('-').filter_map(|p| p.parse().ok()).collect();
            match parts.as_slice() {
                [y, m, d] if (1..=12).contains(m) => {
                    let month = MONTHS[*m as usize - 1];
                    let axis = if many_years { format!("{d} {month} {:02}", y % 100) } else { format!("{d} {month}") };
                    XLabel { axis: axis.into(), full: format!("{d} {month} {y}").into() }
                }
                _ => XLabel { axis: s.clone().into(), full: s.clone().into() },
            }
        }
        (XValue::Text(s), _) => XLabel { axis: ellipsize(s, AXIS_TEXT).into(), full: s.clone().into() },
        (XValue::Number(n), _) => {
            let s = plain(*n, 0, 6);
            XLabel { axis: s.clone().into(), full: s.into() }
        }
    }
}

fn ellipsize(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_owned()
    } else {
        let mut t: String = s.chars().take(max.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}

/// `v` with `min_dec` to `max_dec` decimals (trailing zeros dropped down to `min_dec`) and
/// thousands separated by commas: `plain(12000.5, 0, 6)` is "12,000.5".
pub fn plain(v: f64, min_dec: usize, max_dec: usize) -> String {
    let s = format!("{:.*}", max_dec, v.abs());
    let (int, frac) = s.split_once('.').unwrap_or((&s, ""));
    let mut frac = frac.trim_end_matches('0').to_owned();
    while frac.len() < min_dec {
        frac.push('0');
    }
    let mut grouped = String::new();
    for (i, c) in int.chars().enumerate() {
        if i > 0 && (int.len() - i) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(c);
    }
    let zero = int.chars().all(|c| c == '0') && frac.chars().all(|c| c == '0');
    let sign = if v < 0.0 && !zero { "-" } else { "" };
    if frac.is_empty() { format!("{sign}{grouped}") } else { format!("{sign}{grouped}.{frac}") }
}

/// A number with its unit: "%" and one-character symbols ("$", "€") hug it, words follow it.
fn with_unit(number: String, unit: Option<&str>) -> String {
    match unit {
        None => number,
        Some("%") => format!("{number}%"),
        Some(u) if u.chars().count() == 1 && !u.chars().all(char::is_alphanumeric) => match number.strip_prefix('-') {
            Some(abs) => format!("-{u}{abs}"),
            None => format!("{u}{number}"),
        },
        Some(u) => format!("{number} {u}"),
    }
}

impl Fmt {
    /// The exact value, as a tooltip shows it. percent: a fraction (0.05 reads "5%").
    pub fn exact(&self, v: f64) -> String {
        match self.format {
            YFormat::Number => with_unit(plain(v, 0, 6), self.unit.as_deref()),
            YFormat::Percent => format!("{}%", plain(v * 100.0, 0, 4)),
            YFormat::Currency => with_unit(plain(v, 2, 6), self.unit.as_deref()),
        }
    }

    /// A y-axis tick, short: `step` is the distance between ticks, which sets the decimals.
    /// Word units are left to the axis label; "%" and symbols stay.
    pub fn tick(&self, v: f64, step: f64) -> String {
        let symbol = self.unit.as_deref().filter(|u| *u == "%" || (u.chars().count() == 1 && !u.chars().all(char::is_alphanumeric)));
        match self.format {
            YFormat::Percent => format!("{}%", compact(v * 100.0, step * 100.0)),
            _ => with_unit(compact(v, step), symbol),
        }
    }
}

/// `v` short: 12k, 1.5M, 2B for large values, otherwise as many decimals as `step` needs.
fn compact(v: f64, step: f64) -> String {
    let decimals = |step: f64| {
        if step.is_finite() && step > 0.0 { (1.0 - step.log10().floor()).clamp(0.0, 6.0) as usize } else { 2 }
    };
    let a = v.abs();
    for (scale, suffix) in [(1e9, "B"), (1e6, "M"), (1e3, "k")] {
        if a >= scale * 10.0 || (a >= scale && step >= scale / 10.0) {
            return format!("{}{suffix}", plain(v / scale, 0, decimals(step / scale).min(2)));
        }
    }
    plain(v, 0, decimals(step))
}

// ---- Drawing ----

/// The series colours for the current appearance (eight, distinct in light and dark).
fn color(i: usize) -> Hsla {
    let palette = theme::chart_palette();
    let mut c: Hsla = palette[i % palette.len()].into();
    if i >= palette.len() {
        c.a = 0.6; // pie slices 9–12: the same hues, lighter
    }
    c
}

/// A `show_chart` step in the transcript: the chart, or the fallback. `id` keys its state.
pub fn render(id: &SharedString, step: &ChartStep, window: &mut Window, cx: &mut App) -> AnyElement {
    let card = div()
        .w_full()
        .rounded_md()
        .border_1()
        .border_color(theme::border())
        .bg(theme::tool_bg())
        .px_3()
        .py_2()
        .flex()
        .flex_col()
        .gap_1();
    match step {
        ChartStep::Drawn(d) => card.child(header(&d.title, d.subtitle.as_deref())).child(draw(id, d)).into_any_element(),
        ChartStep::Fallback(f) => card.child(fallback_view(id, f, window, cx)).into_any_element(),
    }
}

fn header(title: &str, subtitle: Option<&str>) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .child(div().text_sm().font_weight(gpui::FontWeight::SEMIBOLD).text_color(theme::text()).child(title.to_owned()))
        .when_some(subtitle, |d, s| d.child(div().text_xs().text_color(theme::text_muted()).child(s.to_owned())))
}

fn legend(items: impl IntoIterator<Item = (Hsla, String)>) -> impl IntoElement {
    div().flex().flex_wrap().gap_x_3().gap_y_1().text_xs().text_color(theme::text_muted()).children(items.into_iter().map(|(c, name)| {
        div().flex().items_center().gap_1().child(div().size(px(8.)).rounded_sm().bg(c)).child(name)
    }))
}

fn axis_caption(text: Option<&str>) -> Option<impl IntoElement> {
    text.map(|t| div().text_xs().text_color(theme::text_faint()).child(t.to_owned()))
}

fn draw(id: &SharedString, d: &Drawn) -> AnyElement {
    let colors: Vec<Hsla> = (0..d.series.len().max(1)).map(color).collect();
    let chart_id = SharedString::from(format!("{id}-chart"));
    let plot_box = || div().w_full().h(px(PLOT_HEIGHT));
    let several = d.series.len() > 1;
    let body: AnyElement = match &d.plot {
        Plot::Lines { area, rows, domain } => {
            let n = rows.len();
            let step_size = (domain.1 - domain.0) / 4.0;
            let (fmt_tick, fmt_tip) = (d.fmt.clone(), d.fmt.clone());
            let rows_x = rows.iter().map(|r| r.x.clone()).collect::<Vec<_>>();
            let (xs, titles) = (Arc::new(rows_x), Arc::new(rows.iter().map(|r| r.x.full.clone()).collect::<Vec<_>>()));
            let drawn_values: Arc<Vec<Vec<f64>>> = Arc::new(rows.iter().map(|r| r.drawn.clone()).collect());
            let present: Arc<Vec<Vec<bool>>> = Arc::new(rows.iter().map(|r| r.values.iter().map(Option::is_some).collect()).collect());
            if !area && d.series.len() == 1 {
                let (xs, vals, titles) = (xs.clone(), drawn_values.clone(), titles.clone());
                let mut chart = LineChart::new(0..n)
                    .id(chart_id)
                    .x(move |i: &usize| xs[*i].axis.clone())
                    .y(move |i: &usize| vals[*i][0])
                    .y_domain(domain.0, domain.1)
                    .y_axis(true)
                    .y_tick_format(move |v| fmt_tick.tick(v, step_size))
                    .x_tick_count(n.clamp(1, X_TICKS))
                    .stroke(colors[0])
                    .linear()
                    .name(SharedString::from(d.series[0].clone()))
                    .tooltip_title(move |i: &usize| titles[*i].clone())
                    .tooltip_value(move |_, v| fmt_tip.exact(v).into());
                if n <= 40 {
                    chart = chart.dot();
                }
                if domain.0 < 0.0 && domain.1 > 0.0 {
                    chart = chart.reference_line(0.0);
                }
                plot_box().child(chart).into_any_element()
            } else {
                let (xs_c, titles) = (xs.clone(), titles.clone());
                let mut chart = AreaChart::new(0..n)
                    .id(chart_id)
                    .x(move |i: &usize| xs_c[*i].axis.clone())
                    .y_domain(domain.0, domain.1)
                    .y_axis(true)
                    .y_tick_format(move |v| fmt_tick.tick(v, step_size))
                    .x_tick_count(n.clamp(1, X_TICKS))
                    .tooltip_title(move |i: &usize| titles[*i].clone())
                    .tooltip_value(move |i: &usize, s, v| {
                        if present[*i].get(s).copied().unwrap_or(false) { fmt_tip.exact(v).into() } else { "no value".into() }
                    });
                for (s, name) in d.series.iter().enumerate() {
                    let vals = drawn_values.clone();
                    let fill: Hsla = if *area { Hsla { a: 0.18, ..colors[s] } } else { Hsla { a: 0.0, ..colors[s] } };
                    chart = chart.y(move |i: &usize| vals[*i][s]).stroke(colors[s]).fill(fill).name(SharedString::from(name.clone())).linear();
                }
                if domain.0 < 0.0 && domain.1 > 0.0 {
                    chart = chart.reference_line(0.0);
                }
                plot_box().child(chart).into_any_element()
            }
        }
        Plot::Bars { categories, bars } => {
            let bars = Arc::new(bars.clone());
            let cats = Arc::new(categories.clone());
            let names = Arc::new(d.series.clone());
            let groups = d.series.len();
            let (lo, hi) = bars.iter().fold((0.0f64, 0.0f64), |(lo, hi), b| (lo.min(b.value), hi.max(b.value)));
            let step_size = (hi - lo) / 4.0;
            let (fmt_tick, fmt_tip) = (d.fmt.clone(), d.fmt.clone());
            let (b1, b2, b3, b4, c1, c2) = (bars.clone(), bars.clone(), bars.clone(), bars.clone(), cats.clone(), cats.clone());
            let colors_fill = colors.clone();
            let chart = BarChart::new(0..bars.len())
                .id(chart_id)
                .band(move |i: &usize| {
                    let b = &b1[*i];
                    // One band per bar; the category is written under its group's middle bar.
                    let label = if b.series == (groups - 1) / 2 || !several { c1[b.category].axis.clone() } else { SharedString::default() };
                    BandKey { bar: *i, label }
                })
                .value(move |i: &usize| b2[*i].value)
                .fill(move |i: &usize, _, _, _| colors_fill[b3[*i].series % colors_fill.len()])
                .value_axis(true)
                .value_tick_format(move |v| fmt_tick.tick(v, step_size))
                .tooltip_title(move |i: &usize| {
                    let b = &b4[*i];
                    if names.len() > 1 { format!("{} · {}", c2[b.category].full, names[b.series]).into() } else { c2[b.category].full.clone() }
                })
                .tooltip_value(move |_, v| fmt_tip.exact(v).into());
            plot_box().child(chart).into_any_element()
        }
        Plot::Candles(series) => {
            let mut col = div().flex().flex_col().gap_2();
            for (s, cs) in series.iter().enumerate() {
                let candles = Arc::new(cs.candles.clone());
                let n = candles.len();
                let fmt = d.fmt.clone();
                let lo = candles.iter().map(|c| c.low).fold(f64::INFINITY, f64::min);
                let hi = candles.iter().map(|c| c.high).fold(f64::NEG_INFINITY, f64::max);
                let range = format!("Low {} · High {}", fmt.exact(lo), fmt.exact(hi));
                let cid = SharedString::from(format!("{chart_id}-{s}"));
                let plot: AnyElement = if cs.flat {
                    let domain = y_domain([lo], false).unwrap_or((lo - 1.0, lo + 1.0));
                    let (c1, c2, c3) = (candles.clone(), candles.clone(), candles.clone());
                    let (ft, fv) = (fmt.clone(), fmt.clone());
                    let step_size = (domain.1 - domain.0) / 4.0;
                    LineChart::new(0..n)
                        .id(cid)
                        .x(move |i: &usize| c1[*i].x.axis.clone())
                        .y(move |i: &usize| c2[*i].close)
                        .y_domain(domain.0, domain.1)
                        .y_axis(true)
                        .y_tick_format(move |v| ft.tick(v, step_size))
                        .x_tick_count(n.clamp(1, X_TICKS))
                        .stroke(colors[0])
                        .dot()
                        .name(SharedString::from(cs.name.clone()))
                        .tooltip_title(move |i: &usize| c3[*i].x.full.clone())
                        .tooltip_value(move |_, v| fv.exact(v).into())
                        .into_any_element()
                } else {
                    let (c1, c2, c3, c4, c5, c6) = (candles.clone(), candles.clone(), candles.clone(), candles.clone(), candles.clone(), candles.clone());
                    let tick_margin = n.div_ceil(X_TICKS).max(1);
                    CandlestickChart::new(0..n)
                        .id(cid)
                        .x(move |i: &usize| CandleKey { ix: *i, label: c1[*i].x.axis.clone() })
                        .open(move |i: &usize| c2[*i].open)
                        .high(move |i: &usize| c3[*i].high)
                        .low(move |i: &usize| c4[*i].low)
                        .close(move |i: &usize| c5[*i].close)
                        .tick_margin(tick_margin)
                        .tooltip_title(move |i: &usize| c6[*i].x.full.clone())
                        .tooltip_value(move |_, _, v| fmt.exact(v).into())
                        .into_any_element()
                };
                col = col
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .text_xs()
                            .text_color(theme::text_muted())
                            .when(series.len() > 1, |d| d.child(div().font_weight(gpui::FontWeight::MEDIUM).child(cs.name.clone())))
                            .child(range),
                    )
                    .child(plot_box().child(plot));
            }
            col.into_any_element()
        }
        Plot::Pie { slices, total } => {
            let slices = Arc::new(slices.clone());
            let (fmt, total) = (d.fmt.clone(), *total);
            let fractions = d.fmt.format == YFormat::Percent && (total - 1.0).abs() < 0.005;
            let (s1, s2) = (slices.clone(), slices.clone());
            let chart = PieChart::new(0..slices.len())
                .id(chart_id)
                .value(move |i: &usize| s1[*i].value as f32)
                .color(move |i: &usize| color(*i))
                .outer_radius(PLOT_HEIGHT * 0.4)
                .inner_radius_ratio(0.55)
                .pad_angle(0.01)
                .tooltip_name(move |i: &usize| s2[*i].name.clone())
                .tooltip_value({
                    let slices = slices.clone();
                    let fmt = fmt.clone();
                    move |i: &usize, _, _| {
                        let v = slices[*i].value;
                        if fractions { fmt.exact(v).into() } else { format!("{} ({}%)", fmt.exact(v), plain(v / total * 100.0, 0, 1)).into() }
                    }
                });
            div()
                .flex()
                .gap_4()
                .items_center()
                .child(div().w(px(PLOT_HEIGHT)).h(px(PLOT_HEIGHT)).flex_none().child(chart))
                .child(legend_column(slices.iter().enumerate().map(|(i, s)| (color(i), s.name.to_string(), fmt.exact(s.value)))))
                .into_any_element()
        }
    };
    let pie = matches!(d.plot, Plot::Pie { .. });
    let candles = matches!(d.plot, Plot::Candles(_));
    div()
        .flex()
        .flex_col()
        .gap_1()
        .when(several && !pie && !candles, |el| el.child(legend(d.series.iter().enumerate().map(|(i, n)| (colors[i], n.clone())))))
        .when(!pie, |el| el.children(axis_caption(d.y_label.as_deref())))
        .child(body)
        .when(!pie, |el| el.children(axis_caption(d.x_label.as_deref()).map(|c| div().flex().justify_center().child(c))))
        .into_any_element()
}

fn legend_column(items: impl Iterator<Item = (Hsla, String, String)>) -> impl IntoElement {
    div().flex().flex_col().gap_1().text_xs().children(items.map(|(c, name, value)| {
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(div().size(px(8.)).flex_none().rounded_sm().bg(c))
            .child(div().text_color(theme::text()).child(name))
            .child(div().text_color(theme::text_muted()).child(value))
    }))
}

/// A bar's band: one per bar (grouped bars share no band), shown as its category or nothing.
#[derive(Clone, PartialEq, Eq, Hash)]
struct BandKey {
    bar: usize,
    label: SharedString,
}

impl From<BandKey> for SharedString {
    fn from(k: BandKey) -> Self {
        k.label
    }
}

/// A candle's band: unique per candle, shown as its date.
#[derive(Clone, PartialEq, Eq, Hash)]
struct CandleKey {
    ix: usize,
    label: SharedString,
}

impl From<CandleKey> for SharedString {
    fn from(k: CandleKey) -> Self {
        k.label
    }
}

fn fallback_view(id: &SharedString, f: &Fallback, window: &mut Window, cx: &mut App) -> AnyElement {
    let open = window.use_keyed_state(SharedString::from(format!("{id}-values")), cx, |_, _| false);
    let is_open = *open.read(cx);
    let rows = f.table.rows.len();
    let mut el = div()
        .flex()
        .flex_col()
        .gap_1()
        .text_sm()
        .child(div().font_weight(gpui::FontWeight::MEDIUM).text_color(theme::text()).child("This chart couldn't be drawn"))
        .when_some(f.title.clone(), |d, t| d.child(div().text_xs().text_color(theme::text_muted()).child(t)))
        .children(f.reasons.iter().take(3).map(|r| div().text_xs().text_color(theme::text_faint()).child(r.clone())));
    if rows > 0 {
        el = el.child(
            div()
                .id(SharedString::from(format!("{id}-values-toggle")))
                .text_xs()
                .cursor_pointer()
                .text_color(theme::accent())
                .child(format!("{} {} values", if is_open { "▾ Hide" } else { "▸ Show" }, rows + f.table.more))
                .on_click(move |_, _, cx| {
                    open.update(cx, |o, cx| {
                        *o = !*o;
                        cx.notify();
                    })
                }),
        );
    }
    if is_open {
        let row = |cells: &[String], head: bool| {
            div().flex().gap_3().children(cells.iter().map(|c| {
                div()
                    .w(px(110.))
                    .flex_none()
                    .truncate()
                    .when(head, |d| d.font_weight(gpui::FontWeight::MEDIUM))
                    .child(c.clone())
            }))
        };
        el = el.child(
            div()
                .flex()
                .flex_col()
                .text_xs()
                .font_family(theme::mono())
                .text_color(theme::text_muted())
                .child(row(&f.table.headers, true))
                .children(f.table.rows.iter().map(|r| row(r, false)))
                .when(f.table.more > 0, |d| d.child(format!("… and {} more rows", f.table.more))),
        );
    }
    el.into_any_element()
}

// ---- The demo ----

/// The chart demo's steps (`BOTABOT_CHART_DEMO=1`): one per chart type, made-up data.
pub fn demo_steps() -> Vec<Value> {
    use serde_json::json;
    // ~60 trading days from 1 Oct 2026, weekends skipped, both rebased to 100.
    let mut dates = Vec::new();
    let (mut m, mut d, mut weekday) = (10u32, 1u32, 4u32); // 1 Oct 2026 is a Thursday
    while dates.len() < 60 {
        if weekday < 5 {
            dates.push(format!("2026-{m:02}-{d:02}"));
        }
        weekday = (weekday + 1) % 7;
        d += 1;
        let days = if m == 11 { 30 } else { 31 };
        if d > days {
            d = 1;
            m += 1;
        }
    }
    let walk = |seed: u64, drift: f64, vol: f64| -> Vec<f64> {
        let mut s = seed;
        let mut v = 100.0;
        let mut out = Vec::new();
        for i in 0..dates.len() {
            if i > 0 {
                s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let r = ((s >> 33) as f64 / (1u64 << 31) as f64) - 0.5;
                v *= 1.0 + drift + r * vol;
            }
            out.push((v * 100.0).round() / 100.0);
        }
        out
    };
    let points = |vals: Vec<f64>| -> Vec<Value> { dates.iter().zip(vals).map(|(d, v)| json!([d, v])).collect() };
    vec![
        json!({"type":"line","title":"MDY vs SPY, last quarter","subtitle":"Demo data — rebased to 100","x":{"kind":"date"},"y":{"label":"Index"},
            "series":[{"name":"MDY","points":points(walk(7, 0.0009, 0.022))},{"name":"SPY","points":points(walk(11, 0.0012, 0.014))}]}),
        json!({"type":"area","title":"Cash balance","x":{"kind":"date"},"y":{"unit":"USD","format":"currency"},
            "series":[{"name":"Cash","points":[["2026-09-30",12000],["2026-10-31",9500],["2026-11-30",-1500]]}]}),
        json!({"type":"bar","title":"Quarterly return","x":{"kind":"category","label":"Quarter"},"y":{"format":"percent"},
            "series":[{"name":"MDY","points":[["Q1",0.031],["Q2",-0.012],["Q3",0.054]]},{"name":"SPY","points":[["Q1",0.025],["Q2",0.008],["Q3",0.041]]}]}),
        json!({"type":"candlestick","title":"SPY daily","x":{"kind":"date"},"y":{"unit":"USD","format":"currency"},
            "series":[{"name":"SPY","points":[["2026-12-08",680.1,684.9,678.2,683.5],["2026-12-09",683.5,686.0,681.0,682.2]]}]}),
        json!({"type":"pie","title":"Portfolio by sector","x":{"kind":"category"},"y":{"format":"percent"},
            "series":[{"name":"Weight","points":[["Tech",0.42],["Health",0.18],["Energy",0.1],["Other",0.3]]}]}),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn drawn(v: Value) -> Drawn {
        match model(&v) {
            ChartStep::Drawn(d) => d,
            ChartStep::Fallback(f) => panic!("fallback: {f:?}"),
        }
    }

    fn fallen(v: &Value) -> Fallback {
        match model(v) {
            ChartStep::Fallback(f) => f,
            ChartStep::Drawn(d) => panic!("drawn: {d:?}"),
        }
    }

    #[test]
    fn matches_show_chart_whatever_the_prefix() {
        assert!(is_show_chart("show_chart"));
        assert!(is_show_chart("mcp__charts__show_chart"));
        assert!(is_show_chart("charts_show_chart"));
        assert!(!is_show_chart("show_charts"));
        assert!(!is_show_chart("polygon_get_aggs"));
    }

    #[test]
    fn line_rebased_with_subtitle() {
        let d = drawn(json!({"type":"line","title":"MDY vs SPY, last quarter","subtitle":"rebased to 100 on 1 Oct","x":{"kind":"date"},"y":{"label":"Index"},
            "series":[{"name":"MDY","points":[["2026-10-01",100],["2026-10-02",100.8],["2026-10-03",101.3]]},
                      {"name":"SPY","points":[["2026-10-01",100],["2026-10-02",100.4],["2026-10-03",100.2]]}]}));
        assert_eq!(d.title, "MDY vs SPY, last quarter");
        assert_eq!(d.subtitle.as_deref(), Some("rebased to 100 on 1 Oct"));
        assert_eq!(d.y_label.as_deref(), Some("Index"));
        assert_eq!(d.series, ["MDY", "SPY"]);
        let Plot::Lines { area: false, rows, domain } = &d.plot else { panic!("{:?}", d.plot) };
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].values, [Some(100.8), Some(100.4)]);
        assert_eq!(rows[0].x.axis.as_ref(), "1 Oct");
        assert_eq!(rows[0].x.full.as_ref(), "1 Oct 2026");
        assert!(domain.0 < 100.0 && domain.1 > 101.3);
    }

    /// Review Focus 1: one point, or every value the same, still has a y range to draw in.
    #[test]
    fn one_point_and_flat_values_draw() {
        let d = drawn(json!({"type":"line","title":"t","x":{"kind":"date"},"series":[{"name":"a","points":[["2026-10-01",5]]}]}));
        let Plot::Lines { rows, domain, .. } = &d.plot else { panic!() };
        assert_eq!(rows.len(), 1);
        assert!(domain.0 < 5.0 && domain.1 > 5.0, "{domain:?}");
        let d = drawn(json!({"type":"area","title":"t","x":{"kind":"number"},"series":[{"name":"a","points":[[1,0],[2,0],[3,0]]}]}));
        let Plot::Lines { domain, .. } = &d.plot else { panic!() };
        assert!(domain.1 > domain.0, "{domain:?}");
        let d = drawn(json!({"type":"line","title":"t","x":{"kind":"number"},"series":[{"name":"a","points":[[1,-3],[2,-3]]}]}));
        let Plot::Lines { domain, .. } = &d.plot else { panic!() };
        assert!(domain.0 < -3.0 && domain.1 > -3.0, "{domain:?}");
        // A flat candlestick has no range for candles: it's drawn as a level line.
        let d = drawn(json!({"type":"candlestick","title":"t","x":{"kind":"date"},"series":[{"name":"a","points":[["2026-10-01",5,5,5,5]]}]}));
        let Plot::Candles(s) = &d.plot else { panic!() };
        assert!(s[0].flat);
        let d = drawn(json!({"type":"candlestick","title":"t","x":{"kind":"date"},"series":[{"name":"a","points":[["2026-10-01",5,6,4,5]]}]}));
        let Plot::Candles(s) = &d.plot else { panic!() };
        assert!(!s[0].flat);
        assert!(y_domain([], false).is_err());
        assert!(y_domain([f64::MAX, -f64::MAX], false).is_err());
    }

    #[test]
    fn area_starts_at_zero_and_keeps_negatives() {
        let d = drawn(json!({"type":"area","title":"Cash balance","x":{"kind":"date"},"y":{"unit":"USD","format":"currency"},
            "series":[{"name":"Cash","points":[["2026-09-30",12000],["2026-10-31",9500],["2026-11-30",-1500]]}]}));
        let Plot::Lines { area: true, rows, domain } = &d.plot else { panic!() };
        assert_eq!(rows[2].values, [Some(-1500.0)]);
        assert!(domain.0 < -1500.0 && domain.1 > 12000.0);
        assert_eq!(d.y_label.as_deref(), Some("USD"));
        let d = drawn(json!({"type":"area","title":"t","x":{"kind":"number"},"series":[{"name":"a","points":[[1,10],[2,20]]}]}));
        let Plot::Lines { domain, .. } = &d.plot else { panic!() };
        assert_eq!(domain.0, 0.0);
    }

    #[test]
    fn interior_gaps_are_drawn_through_and_shown_as_missing() {
        let d = drawn(json!({"type":"line","title":"t","x":{"kind":"number"},"series":[
            {"name":"a","points":[[1,10],[2,20],[3,30]]},
            {"name":"b","points":[[1,0],[3,4]]}]}));
        let Plot::Lines { rows, .. } = &d.plot else { panic!() };
        assert_eq!(rows[1].values, [Some(20.0), None]);
        assert_eq!(rows[1].drawn, [20.0, 2.0]);
    }

    #[test]
    fn series_over_different_ranges_fall_back() {
        let f = fallen(&json!({"type":"line","title":"t","x":{"kind":"date"},"series":[
            {"name":"a","points":[["2026-10-01",1],["2026-10-02",2]]},
            {"name":"b","points":[["2026-10-02",1],["2026-10-03",2]]}]}));
        assert!(f.reasons[0].contains("same range"), "{f:?}");
        assert_eq!(f.table.rows.len(), 4);
    }

    #[test]
    fn number_x_sorted_across_series() {
        let d = drawn(json!({"type":"line","title":"Yield curve","x":{"kind":"number","label":"Years"},"y":{"unit":"%"},
            "series":[{"name":"UST","points":[[30,4.6],[2,4.1],[10,4.3]]}]}));
        let Plot::Lines { rows, .. } = &d.plot else { panic!() };
        let xs: Vec<&str> = rows.iter().map(|r| r.x.axis.as_ref()).collect();
        assert_eq!(xs, ["2", "10", "30"]);
        assert_eq!(d.x_label.as_deref(), Some("Years"));
        assert_eq!(d.fmt.exact(4.6), "4.6%");
    }

    #[test]
    fn bars_group_by_category_in_the_order_given() {
        let d = drawn(json!({"type":"bar","title":"Quarterly return","x":{"kind":"category","label":"Quarter"},"y":{"format":"percent"},
            "series":[{"name":"MDY","points":[["Q1",0.031],["Q2",-0.012],["Q3",0.054]]},{"name":"SPY","points":[["Q3",0.041],["Q1",0.025]]}]}));
        let Plot::Bars { categories, bars } = &d.plot else { panic!() };
        let cats: Vec<&str> = categories.iter().map(|c| c.full.as_ref()).collect();
        assert_eq!(cats, ["Q1", "Q2", "Q3"]);
        let order: Vec<(usize, usize)> = bars.iter().map(|b| (b.category, b.series)).collect();
        assert_eq!(order, [(0, 0), (0, 1), (1, 0), (2, 0), (2, 1)]);
        assert_eq!(bars[2].value, -0.012);
        assert_eq!(d.fmt.exact(bars[2].value), "-1.2%");
    }

    #[test]
    fn pie_slices_and_total() {
        let d = drawn(json!({"type":"pie","title":"Portfolio by sector","x":{"kind":"category"},"y":{"format":"percent"},
            "series":[{"name":"Weight","points":[["Tech",0.42],["Health",0.18],["Energy",0.1],["Other",0.3]]}]}));
        let Plot::Pie { slices, total } = &d.plot else { panic!() };
        assert_eq!(slices.len(), 4);
        assert!((total - 1.0).abs() < 1e-9);
        assert_eq!(d.fmt.exact(slices[0].value), "42%");
    }

    #[test]
    fn candlestick_keeps_ohlc() {
        let d = drawn(json!({"type":"candlestick","title":"SPY daily","x":{"kind":"date"},"y":{"unit":"USD","format":"currency"},
            "series":[{"name":"SPY","points":[["2026-12-08",680.1,684.9,678.2,683.5],["2026-12-09",683.5,686.0,681.0,682.2]]}]}));
        let Plot::Candles(s) = &d.plot else { panic!() };
        assert_eq!(s[0].candles[1], Candle { x: XLabel { axis: "9 Dec".into(), full: "9 Dec 2026".into() }, open: 683.5, high: 686.0, low: 681.0, close: 682.2 });
        assert_eq!(d.fmt.exact(683.5), "683.50 USD");
    }

    /// Review Focus 4: arguments cut off or malformed (as history may hold them) → fallback.
    #[test]
    fn cut_or_malformed_arguments_fall_back() {
        let cut = Value::String(r#"{"type":"line","title":"MDY","x":{"kind":"date"},"series":[{"name":"MDY","points":[["2026-10-01",100],["2026-1"#.into());
        let f = fallen(&cut);
        assert!(f.reasons[0].contains("cut off"));
        assert!(f.table.rows.is_empty());
        assert!(matches!(model(&Value::Null), ChartStep::Fallback(_)));
        assert!(matches!(model(&json!([1, 2])), ChartStep::Fallback(_)));
        // Valid JSON as text (some stores keep args as a string) still draws.
        let text = Value::String(json!({"type":"bar","title":"t","x":{"kind":"category"},"series":[{"name":"a","points":[["x",1]]}]}).to_string());
        assert!(matches!(model(&text), ChartStep::Drawn(_)));
        // Wrong shapes: the values there are still listed.
        let f = fallen(&json!({"type":"line","title":"Prices\u{202e}","x":{"kind":"date"},"series":[
            {"name":"A","points":[["2026-10-01",1],["Q1","two"],{"x":1},null]},
            {"name":7,"points":"no"}]}));
        assert_eq!(f.title.as_deref(), Some("Prices"));
        assert!(!f.reasons.is_empty());
        assert_eq!(f.table.headers, ["Series", "x", "y"]);
        assert_eq!(f.table.rows[0], ["A", "2026-10-01", "1"]);
        assert_eq!(f.table.rows[1], ["A", "Q1", "two"]);
        assert_eq!(f.table.rows[2], ["A", "?", ""]);
        assert_eq!(f.table.rows.len(), 4);
        // Over a cap: refused, the values listed (capped, and the rest counted).
        let many: Vec<Value> = (0..2001).map(|i| json!([i, i])).collect();
        let f = fallen(&json!({"type":"line","title":"t","x":{"kind":"number"},"series":[{"name":"a","points":many}]}));
        assert!(f.reasons.iter().any(|r| r.contains("2001 points")), "{f:?}");
        assert_eq!(f.table.rows.len(), TABLE_ROWS);
        assert_eq!(f.table.more, 2001 - TABLE_ROWS);
        let f = fallen(&json!({"type":"candlestick","title":"t","x":{"kind":"date"},"series":[{"name":"a","points":[["2026-10-01",1,2]]}]}));
        assert_eq!(f.table.headers, ["Series", "x", "y", ""]);
        let f = fallen(&json!({"type":"candlestick","title":"t","x":{"kind":"date"},"series":[{"name":"a","points":[["2026-10-01",5,4,6,5]]}]}));
        assert_eq!(f.table.headers, ["Series", "x", "open", "high", "low", "close"]);
    }

    #[test]
    fn exact_values() {
        let pct = Fmt { format: YFormat::Percent, unit: None };
        assert_eq!(pct.exact(0.05), "5%");
        assert_eq!(pct.exact(0.031), "3.1%");
        assert_eq!(pct.exact(-0.012), "-1.2%");
        assert_eq!(pct.exact(5.0), "500%"); // 5 is 500%: percent values are fractions
        assert_eq!(pct.exact(0.12345), "12.345%");
        let usd = Fmt { format: YFormat::Currency, unit: Some("USD".into()) };
        assert_eq!(usd.exact(12000.0), "12,000.00 USD");
        assert_eq!(usd.exact(-1500.0), "-1,500.00 USD");
        assert_eq!(usd.exact(683.456), "683.456 USD");
        let dollars = Fmt { format: YFormat::Currency, unit: Some("$".into()) };
        assert_eq!(dollars.exact(-1500.5), "-$1,500.50");
        let num = Fmt { format: YFormat::Number, unit: None };
        assert_eq!(num.exact(100.8), "100.8");
        assert_eq!(num.exact(1234567.891), "1,234,567.891");
        assert_eq!(num.exact(-0.0000001), "0");
        assert_eq!(num.exact(0.1 + 0.2), "0.3");
        let bps = Fmt { format: YFormat::Number, unit: Some("bps".into()) };
        assert_eq!(bps.exact(25.0), "25 bps");
    }

    #[test]
    fn ticks_are_short() {
        let usd = Fmt { format: YFormat::Currency, unit: Some("USD".into()) };
        assert_eq!(usd.tick(12000.0, 3000.0), "12k");
        assert_eq!(usd.tick(-1500.0, 3000.0), "-1.5k");
        assert_eq!(usd.tick(2_500_000.0, 500_000.0), "2.5M");
        let num = Fmt { format: YFormat::Number, unit: None };
        assert_eq!(num.tick(100.25, 0.5), "100.25");
        assert_eq!(num.tick(100.0, 0.5), "100");
        assert_eq!(num.tick(101.5, 2.5), "101.5");
        let pct = Fmt { format: YFormat::Percent, unit: None };
        assert_eq!(pct.tick(0.05, 0.01), "5%");
        assert_eq!(pct.tick(0.025, 0.005), "2.5%");
        let dollars = Fmt { format: YFormat::Currency, unit: Some("$".into()) };
        assert_eq!(dollars.tick(680.0, 2.0), "$680");
    }

    #[test]
    fn dates_over_years_carry_the_year() {
        let d = drawn(json!({"type":"line","title":"t","x":{"kind":"date"},"series":[{"name":"a","points":[["2025-12-31",1],["2026-01-02",2]]}]}));
        let Plot::Lines { rows, .. } = &d.plot else { panic!() };
        assert_eq!(rows[0].x.axis.as_ref(), "31 Dec 25");
    }

    #[test]
    fn long_categories_are_shortened_on_the_axis_only() {
        let long = "A category label of forty characters ok";
        let d = drawn(json!({"type":"bar","title":"t","x":{"kind":"category"},"series":[{"name":"a","points":[[long,1]]}]}));
        let Plot::Bars { categories, .. } = &d.plot else { panic!() };
        assert_eq!(categories[0].axis.chars().count(), AXIS_TEXT);
        assert_eq!(categories[0].full.as_ref(), long);
    }

    #[test]
    fn demo_steps_all_draw() {
        let steps = demo_steps();
        assert_eq!(steps.len(), 5);
        for s in &steps {
            assert!(matches!(model(s), ChartStep::Drawn(_)), "{s}");
        }
        let line = drawn(steps[0].clone());
        assert_eq!(line.series, ["MDY", "SPY"]);
        assert_eq!(line.subtitle.as_deref(), Some("Demo data — rebased to 100"));
        let Plot::Lines { rows, .. } = &line.plot else { panic!() };
        assert_eq!(rows.len(), 60);
        assert_eq!(rows[0].values, [Some(100.0), Some(100.0)]);
    }
}
