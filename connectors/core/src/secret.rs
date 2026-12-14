//! A credential that can't be printed by accident.

use std::fmt;

use anyhow::bail;
use reqwest::header::HeaderValue;

/// A credential: an API key, a client secret, a delegated access token. Trimmed on the way in
/// (one read from a Secret file keeps a trailing newline, which makes a header value illegal).
/// `Debug` and `Display` print `Secret(***)`. The value leaves only as a header value marked
/// sensitive, or through [`Secret::expose_secret`] for a request body that must carry it.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    /// Wraps a value already in hand (for example a bearer token taken from a request). Trimmed.
    pub fn new(value: String) -> Secret {
        let trimmed = value.trim();
        if trimmed.len() == value.len() { Secret(value) } else { Secret(trimmed.to_string()) }
    }

    /// Reads `var` from the environment. A missing or blank (after trimming) value is an error
    /// naming the variable, never the value, so a broken Secret shows as a crash-looping pod
    /// rather than as 401s from the upstream.
    pub fn from_env(var: &str) -> anyhow::Result<Secret> {
        let Ok(value) = std::env::var(var) else { bail!("{var} is not set") };
        let secret = Secret::new(value);
        if secret.is_empty() {
            bail!("{var} is blank");
        }
        Ok(secret)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The value as an HTTP header value, optionally after a scheme (`Some("Bearer")`), marked
    /// sensitive so `http`'s own `Debug` redacts it. `None` when the value has characters a header
    /// can't carry (the error must not repeat the value, so there is nothing more to say).
    pub fn header_value(&self, scheme: Option<&str>) -> Option<HeaderValue> {
        let raw = match scheme {
            Some(scheme) => format!("{scheme} {}", self.0),
            None => self.0.clone(),
        };
        let mut value = HeaderValue::from_str(&raw).ok()?;
        value.set_sensitive(true);
        Some(value)
    }

    /// The raw value, for the few places that must send it in a body (an OAuth token request).
    /// Never log or format what this returns.
    pub fn expose_secret(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(***)")
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(***)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacted_in_debug_and_display() {
        let s = Secret::new("hunter2".into());
        assert_eq!(format!("{s:?}"), "Secret(***)");
        assert_eq!(format!("{s}"), "Secret(***)");
        assert_eq!(format!("{:?}", Some(s.clone())), "Some(Secret(***))");
    }

    #[test]
    fn bearer_header_strips_key() {
        // Was polygon's `auth_header_strips_key`.
        let bearer = |k: &str| Secret::new(k.into()).header_value(Some("Bearer")).unwrap();
        assert_eq!(bearer("abc123\n"), "Bearer abc123");
        assert_eq!(bearer("  k "), "Bearer k");
        assert!(bearer("k").is_sensitive());
        assert!(!format!("{:?}", bearer("abc123")).contains("abc123"));
    }

    #[test]
    fn header_value_refuses_inner_newline() {
        assert!(Secret::new("a\nb".into()).header_value(None).is_none());
    }

    #[test]
    fn from_env_refuses_missing_or_blank() {
        // Each test uses its own variable name: the environment is shared by parallel tests.
        // SAFETY: only these test-owned names are written, and nothing else reads them.
        unsafe {
            std::env::set_var("CONNECTOR_CORE_TEST_BLANK", " \n");
            std::env::set_var("CONNECTOR_CORE_TEST_SET", "key\n");
        }
        let missing = Secret::from_env("CONNECTOR_CORE_TEST_MISSING").unwrap_err().to_string();
        assert_eq!(missing, "CONNECTOR_CORE_TEST_MISSING is not set");
        let blank = Secret::from_env("CONNECTOR_CORE_TEST_BLANK").unwrap_err().to_string();
        assert_eq!(blank, "CONNECTOR_CORE_TEST_BLANK is blank");
        assert_eq!(Secret::from_env("CONNECTOR_CORE_TEST_SET").unwrap().expose_secret(), "key");
    }
}
