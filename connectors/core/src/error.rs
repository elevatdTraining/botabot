//! One error type for every connector, its `{"error": "..."}` body, and its HTTP status.
//!
//! Over MCP an error is an ordinary success result carrying `{"error": "..."}` (agents read it;
//! the Python servers did the same). Over HTTP it is the same body with [`ConnectorError::http_status`].

use serde::Serialize;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectorError {
    /// The caller's arguments were refused. The text is the whole message.
    Invalid(String),
    /// The upstream answered with a status we don't pass on as a result (a 3xx, since redirects
    /// are never followed, or a 4xx/5xx), or with a body we couldn't use. `msg` is the upstream's
    /// own message, at most 200 characters.
    Upstream { status: u16, msg: String },
    /// The upstream couldn't be reached, or didn't answer in time. The text says what happened;
    /// it may name the URL, which never carries a credential.
    Unreachable(String),
    /// Too many calls: the upstream's 429, or the connector's own limit. Seconds to wait, if known.
    RateLimited { retry_after: Option<u64> },
    /// The upstream answered, but there was nothing for the request. The text is the whole message.
    NoData(String),
    /// The upstream refused the credential (HTTP 401). `msg` is the upstream's own message.
    Unauthorized(String),
}

/// The JSON body of every error result: `{"error": "..."}`.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct ErrorBody {
    pub error: String,
}

impl ConnectorError {
    /// The agent-facing text. `service` names the upstream in it (`polygon`):
    /// `polygon returned 429: ...`, `could not reach polygon: ...`.
    pub fn message(&self, service: &str) -> String {
        match self {
            ConnectorError::Invalid(m) | ConnectorError::NoData(m) => m.clone(),
            ConnectorError::Upstream { status, msg } => {
                format!("{service} returned {status}: {msg}")
            }
            ConnectorError::Unauthorized(msg) => format!("{service} returned 401: {msg}"),
            ConnectorError::Unreachable(detail) => format!("could not reach {service}: {detail}"),
            ConnectorError::RateLimited { retry_after: Some(s) } => format!("rate limited: try again in {s}s"),
            ConnectorError::RateLimited { retry_after: None } => "rate limited: try again later".into(),
        }
    }

    pub fn body(&self, service: &str) -> ErrorBody {
        ErrorBody { error: self.message(service) }
    }

    /// The status an HTTP face answers with.
    pub fn http_status(&self) -> u16 {
        match self {
            ConnectorError::Invalid(_) => 400,
            ConnectorError::Unauthorized(_) => 401,
            ConnectorError::NoData(_) => 404,
            ConnectorError::RateLimited { .. } => 429,
            ConnectorError::Upstream { .. } => 502,
            ConnectorError::Unreachable(_) => 504,
        }
    }

    /// `Retry-After` seconds for an HTTP face, when known.
    pub fn retry_after(&self) -> Option<u64> {
        match self {
            ConnectorError::RateLimited { retry_after } => *retry_after,
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn messages_keep_todays_polygon_strings() {
        let up = ConnectorError::Upstream { status: 429, msg: "exceeded the request limit".into() };
        assert_eq!(up.message("polygon"), "polygon returned 429: exceeded the request limit");
        assert_eq!(ConnectorError::Unauthorized("bad key".into()).message("polygon"), "polygon returned 401: bad key");
        assert_eq!(ConnectorError::Unreachable("x".into()).message("polygon"), "could not reach polygon: x");
        assert_eq!(ConnectorError::NoData("no data for APPL".into()).message("polygon"), "no data for APPL");
        assert_eq!(ConnectorError::Invalid("invalid date".into()).message("polygon"), "invalid date");
        assert_eq!(ConnectorError::RateLimited { retry_after: Some(7) }.message("p"), "rate limited: try again in 7s");
        assert_eq!(ConnectorError::RateLimited { retry_after: None }.message("p"), "rate limited: try again later");
    }

    #[test]
    fn body_is_error_object() {
        let b = ConnectorError::Invalid("bad".into()).body("polygon");
        assert_eq!(serde_json::to_value(b).unwrap(), json!({"error":"bad"}));
    }

    #[test]
    fn http_status_mapping() {
        assert_eq!(ConnectorError::Invalid(String::new()).http_status(), 400);
        assert_eq!(ConnectorError::Unauthorized(String::new()).http_status(), 401);
        assert_eq!(ConnectorError::NoData(String::new()).http_status(), 404);
        assert_eq!(ConnectorError::RateLimited { retry_after: Some(3) }.http_status(), 429);
        assert_eq!(ConnectorError::RateLimited { retry_after: Some(3) }.retry_after(), Some(3));
        assert_eq!(ConnectorError::Upstream { status: 500, msg: String::new() }.http_status(), 502);
        assert_eq!(ConnectorError::Unreachable(String::new()).http_status(), 504);
    }
}
