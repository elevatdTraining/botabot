//! Entra access tokens, verified against the tenant's published keys.
//!
//! Two kinds pass through the broker: the person's Botabot sign-in (on the link routes; the kagent
//! gateway checks it too, the broker checks again because it holds people's refresh tokens), and
//! the person's token for the Agent ID blueprint (from the link's code redemption and from each
//! refresh), whose `oid` must be the person the broker is acting for.
//!
//! RS256 only; issuer, audience and `exp` required; keys from the JWKS, refetched when a token
//! names a key we don't have (Entra rotates keys), at most once a minute.

use std::time::{Duration, Instant};

use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use serde::Deserialize;
use tokio::sync::RwLock;

/// What the broker uses from a verified token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Claims {
    pub oid: String,
    /// `upn`, or `preferred_username` when the token has no `upn`.
    pub upn: Option<String>,
    pub roles: Vec<String>,
    /// The app the token was issued to: `azp` (v2 tokens) or `appid` (v1). An agent identity's
    /// on-behalf-of token names the person's `oid` too; only this tells them apart.
    pub client: Option<String>,
    /// When it was issued (`iat`, seconds since the epoch), if it says.
    pub iat: Option<u64>,
}

#[derive(Deserialize)]
struct RawClaims {
    #[serde(default)]
    oid: String,
    #[serde(default)]
    upn: Option<String>,
    #[serde(default)]
    preferred_username: Option<String>,
    #[serde(default)]
    roles: Vec<String>,
    #[serde(default)]
    azp: Option<String>,
    #[serde(default)]
    appid: Option<String>,
    #[serde(default)]
    iat: Option<u64>,
}

struct Keys {
    set: JwkSet,
    fetched: Option<Instant>,
}

pub struct EntraVerifier {
    issuer: String,
    jwks_uri: String,
    http: reqwest::Client,
    keys: RwLock<Keys>,
}

const REFETCH_AFTER: Duration = Duration::from_secs(60);

impl EntraVerifier {
    pub fn new(issuer: &str, jwks_uri: &str) -> EntraVerifier {
        EntraVerifier {
            issuer: issuer.to_string(),
            jwks_uri: jwks_uri.to_string(),
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(15))
                .build()
                .expect("reqwest client"),
            keys: RwLock::new(Keys { set: JwkSet { keys: Vec::new() }, fetched: None }),
        }
    }

    async fn key_for(&self, kid: &str) -> Result<DecodingKey, String> {
        if let Some(jwk) = self.keys.read().await.set.find(kid) {
            return DecodingKey::from_jwk(jwk).map_err(|_| "unusable signing key".to_string());
        }
        let mut keys = self.keys.write().await;
        let fresh = keys.fetched.is_some_and(|t| t.elapsed() < REFETCH_AFTER);
        if !fresh && keys.set.find(kid).is_none() {
            // Count the attempt even if it fails, so a bad JWKS can't be hammered.
            keys.fetched = Some(Instant::now());
            let set = self
                .http
                .get(&self.jwks_uri)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| format!("fetching the tenant's signing keys: {}", e.without_url()))?
                .json::<JwkSet>()
                .await
                .map_err(|e| format!("parsing the tenant's signing keys: {}", e.without_url()))?;
            log::info!("fetched {} signing keys", set.keys.len());
            keys.set = set;
        }
        let jwk = keys.set.find(kid).ok_or_else(|| format!("unknown signing key {kid}"))?;
        DecodingKey::from_jwk(jwk).map_err(|_| "unusable signing key".to_string())
    }

    /// Verifies `token`: RS256 signature by a published key, issuer, `audience`, `exp` (and `nbf`
    /// when present), a non-empty `oid`, and `required_role` among its `roles`. The error text
    /// never repeats the token.
    pub async fn verify(&self, token: &str, audience: &str, required_role: &str) -> Result<Claims, String> {
        self.verify_for(token, &[audience], Some(required_role)).await
    }

    /// As [`EntraVerifier::verify`], for a token whose audience is any of `audiences`, and that
    /// needs `required_role` only when one is given.
    pub async fn verify_for(
        &self,
        token: &str,
        audiences: &[&str],
        required_role: Option<&str>,
    ) -> Result<Claims, String> {
        let header = decode_header(token).map_err(|e| format!("bad token: {e}"))?;
        if header.alg != Algorithm::RS256 {
            return Err(format!("token algorithm {:?} not accepted", header.alg));
        }
        let kid = header.kid.ok_or("token has no key id")?;
        let key = self.key_for(&kid).await?;
        let mut v = Validation::new(Algorithm::RS256);
        v.set_audience(audiences);
        v.set_issuer(&[&self.issuer]);
        v.set_required_spec_claims(&["exp", "iss", "aud"]);
        v.validate_nbf = true;
        v.leeway = 60;
        let c = decode::<RawClaims>(token, &key, &v).map_err(|e| format!("token rejected: {e}"))?.claims;
        if c.oid.is_empty() {
            return Err("token has no object id".into());
        }
        if let Some(role) = required_role
            && !c.roles.iter().any(|r| r == role)
        {
            return Err(format!("your account doesn't have the {role} role"));
        }
        Ok(Claims {
            oid: c.oid,
            upn: c.upn.or(c.preferred_username),
            roles: c.roles,
            client: c.azp.or(c.appid),
            iat: c.iat,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{self, ISSUER, KID, jwt, jwt_signed, jwt_unsigned, tenant};
    use axum::routing::get;
    use jsonwebtoken::{EncodingKey, Header, encode};
    use serde_json::json;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const AUD: &str = "aud-botabot";
    const ROLE: &str = "Botabot.User";

    /// Serves the fake tenant's JWKS, counting fetches.
    async fn jwks() -> (String, Arc<AtomicUsize>) {
        let count = Arc::new(AtomicUsize::new(0));
        let app = axum::Router::new().route(
            "/keys",
            get({
                let count = count.clone();
                move || {
                    count.fetch_add(1, Ordering::SeqCst);
                    async { axum::Json(tenant().jwks.clone()) }
                }
            }),
        );
        (format!("{}/keys", testutil::spawn(app).await), count)
    }

    fn good() -> serde_json::Value {
        json!({ "aud": AUD, "oid": "oid-1", "upn": "sam@example.com", "roles": [ROLE] })
    }

    fn with(edit: serde_json::Value) -> String {
        let mut c = good();
        for (k, v) in edit.as_object().unwrap() {
            c[k] = v.clone();
        }
        jwt(c)
    }

    #[tokio::test]
    async fn verify_accepts_a_good_token() {
        let (uri, _) = jwks().await;
        let v = EntraVerifier::new(ISSUER, &uri);
        let c = v.verify(&jwt(good()), AUD, ROLE).await.unwrap();
        assert_eq!(
            c,
            Claims {
                oid: "oid-1".into(),
                upn: Some("sam@example.com".into()),
                roles: vec![ROLE.into()],
                client: None,
                iat: c.iat,
            }
        );
        assert!(c.iat.is_some_and(|t| t.abs_diff(testutil::now()) < 5), "{:?}", c.iat);
        // The client: azp (v2), or appid (v1).
        let c = v.verify(&with(json!({"azp": "app-2"})), AUD, ROLE).await.unwrap();
        assert_eq!(c.client.as_deref(), Some("app-2"));
        let c = v.verify(&with(json!({"appid": "app-1"})), AUD, ROLE).await.unwrap();
        assert_eq!(c.client.as_deref(), Some("app-1"));
        // preferred_username stands in for upn (v2 tokens carry it by default).
        let c = v.verify(&with(json!({"upn": null, "preferred_username": "p@example.com"})), AUD, ROLE).await.unwrap();
        assert_eq!(c.upn.as_deref(), Some("p@example.com"));
    }

    #[tokio::test]
    async fn verify_rejects_wrong_audience_issuer_alg_and_missing_role() {
        let (uri, _) = jwks().await;
        let v = EntraVerifier::new(ISSUER, &uri);
        let hs256 = {
            let mut h = Header::new(jsonwebtoken::Algorithm::HS256);
            h.kid = Some(KID.into());
            let mut c = good();
            c["iss"] = json!(ISSUER);
            c["exp"] = json!(testutil::now() + 3600);
            encode(&h, &c, &EncodingKey::from_secret(b"guessable").unwrap()).unwrap()
        };
        let cases = [
            ("wrong audience", with(json!({"aud": "someone-else"}))),
            ("wrong issuer", with(json!({"iss": "https://login.example/other/v2.0"}))),
            ("HS256", hs256),
            ("alg none", jwt_unsigned(good())),
            ("missing role", with(json!({"roles": ["Botabot.Other"]}))),
            ("no roles claim", with(json!({"roles": null}))),
            ("no exp", with(json!({"exp": null}))),
            ("expired", with(json!({"exp": testutil::now() - 3600}))),
            ("not yet valid", with(json!({"nbf": testutil::now() + 3600}))),
            ("unknown key", jwt_signed(good(), &tenant().stranger, "other-kid")),
            ("known kid, wrong key", jwt_signed(good(), &tenant().stranger, KID)),
            ("no oid", with(json!({"oid": null}))),
            ("empty oid", with(json!({"oid": ""}))),
            ("garbage", "not.a.token".to_string()),
            ("empty", String::new()),
        ];
        for (name, token) in cases {
            assert!(v.verify(&token, AUD, ROLE).await.is_err(), "{name} was accepted");
        }
    }

    #[tokio::test]
    async fn verify_for_takes_any_listed_audience_and_an_optional_role() {
        let (uri, _) = jwks().await;
        let v = EntraVerifier::new(ISSUER, &uri);
        let bp = |aud: &str| with(json!({"aud": aud, "roles": null}));
        for aud in ["bp-id", "api://bp-id"] {
            let c = v.verify_for(&bp(aud), &["bp-id", "api://bp-id"], None).await.unwrap();
            assert_eq!(c.oid, "oid-1");
        }
        assert!(v.verify_for(&bp("other"), &["bp-id", "api://bp-id"], None).await.is_err());
        assert!(v.verify_for(&bp("bp-id"), &["bp-id"], Some(ROLE)).await.is_err(), "role still checked when asked");
        assert!(v.verify_for(&with(json!({"oid": null, "aud": "bp-id"})), &["bp-id"], None).await.is_err());
    }

    #[tokio::test]
    async fn unknown_kid_refetches_keys_at_most_once_a_minute() {
        let (uri, count) = jwks().await;
        let v = EntraVerifier::new(ISSUER, &uri);
        v.verify(&jwt(good()), AUD, ROLE).await.unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 1);
        v.verify(&jwt(good()), AUD, ROLE).await.unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 1, "known key refetched");
        for _ in 0..3 {
            assert!(v.verify(&jwt_signed(good(), &tenant().stranger, "rotated"), AUD, ROLE).await.is_err());
        }
        assert_eq!(count.load(Ordering::SeqCst), 1, "unknown kid refetched within a minute");
    }

    #[tokio::test]
    async fn unreachable_jwks_is_an_error_not_a_pass() {
        let v = EntraVerifier::new(ISSUER, "http://127.0.0.1:9/keys");
        assert!(v.verify(&jwt(good()), AUD, ROLE).await.is_err());
    }
}
