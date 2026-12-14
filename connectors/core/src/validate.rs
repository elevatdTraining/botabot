//! Checks for values that are spliced into an upstream URL path. A `/`, `..`, `?`, `#` or `%` in
//! one would reach another endpoint, so each is refused unless the caller's character rule allows
//! it, and `..` is refused always.
//!
//! The errors are generic (`invalid value "..."`); a connector maps them to its own wording.

use crate::ConnectorError;

/// `s` when it is 1 to `max_len` characters, every character passes `allowed`, and it never
/// contains `..`.
pub fn path_segment(s: &str, allowed: fn(char) -> bool, max_len: usize) -> Result<&str, ConnectorError> {
    let len = s.chars().count();
    if len == 0 || len > max_len || !s.chars().all(allowed) || s.contains("..") {
        return Err(ConnectorError::Invalid(format!("invalid value {s:?}")));
    }
    Ok(s)
}

/// `s` when it has the shape `YYYY-MM-DD` (digits and dashes only; the calendar isn't checked).
pub fn iso_date(s: &str) -> Result<&str, ConnectorError> {
    let b = s.as_bytes();
    let shape_ok = b.len() == 10
        && b.iter().enumerate().all(|(i, c)| if i == 4 || i == 7 { *c == b'-' } else { c.is_ascii_digit() });
    if !shape_ok {
        return Err(ConnectorError::Invalid(format!("invalid date {s:?}: use YYYY-MM-DD")));
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ticker_char(c: char) -> bool {
        c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':')
    }

    #[test]
    fn path_segment_accepts_and_refuses() {
        for t in ["AAPL", "BRK.A", "X:BTCUSD", "O:SPY251219C00650000"] {
            assert_eq!(path_segment(t, ticker_char, 32), Ok(t));
        }
        // Moved from polygon's validate_refuses_path_escapes.
        for t in [
            "../../v1/marketstatus/now#",
            "AAPL/prev",
            "..",
            "A..B",
            "",
            "AA PL",
            "%2e%2e",
            "AAPL?x=1",
            &"A".repeat(33),
        ] {
            assert!(path_segment(t, ticker_char, 32).is_err(), "{t:?}");
        }
        assert_eq!(path_segment("a/b", |_| true, 10), Ok("a/b"), "the caller's rule decides the characters");
        assert!(path_segment("a..b", |_| true, 10).is_err(), "but never ..");
        assert_eq!(
            path_segment("../x", ticker_char, 32),
            Err(ConnectorError::Invalid("invalid value \"../x\"".into()))
        );
    }

    #[test]
    fn iso_date_shape() {
        assert_eq!(iso_date("2026-06-01"), Ok("2026-06-01"));
        for d in ["2026-06-01/../../../v1/marketstatus/now", "2026-6-1", "yesterday", "", "2026-06-0a"] {
            assert!(iso_date(d).is_err(), "{d:?}");
        }
        assert_eq!(iso_date("x"), Err(ConnectorError::Invalid("invalid date \"x\": use YYYY-MM-DD".into())));
    }
}
