//! Linear webhooks: signature check, freshness check and mapping to CloudEvents.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::Sha256;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::source::{EventSource, Rejected};
use crate::{CloudEvent, clean_title};

type HmacSha256 = Hmac<Sha256>;

/// How far a delivery's timestamp may be from now, either way.
const MAX_SKEW: Duration = Duration::from_secs(60);

/// A Linear webhook source, keyed by the webhook's signing secret.
pub struct Linear {
    secret: Vec<u8>,
}

impl Linear {
    /// An empty secret is refused: it would make every signature forgeable.
    pub fn new(secret: &[u8]) -> Result<Linear, Rejected> {
        if secret.is_empty() {
            return Err(Rejected::Signature);
        }
        Ok(Linear { secret: secret.to_vec() })
    }
}

fn malformed(reason: &str) -> Rejected {
    Rejected::Malformed(reason.to_string())
}

fn str_at<'a>(v: &'a Value, path: &[&str]) -> Option<&'a str> {
    let mut cur = v;
    for key in path {
        cur = cur.get(key)?;
    }
    cur.as_str().filter(|s| !s.is_empty())
}

fn webhook_timestamp_ms(v: &Value) -> Option<i64> {
    v.get("webhookTimestamp")?.as_i64()
}

impl EventSource for Linear {
    fn kind(&self) -> &'static str {
        "linear"
    }

    fn verify(&self, headers: &http::HeaderMap, body: &[u8], now: SystemTime) -> Result<(), Rejected> {
        let sig = headers
            .get("linear-signature")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| hex::decode(s.trim()).ok())
            .ok_or(Rejected::Signature)?;
        let mut mac = HmacSha256::new_from_slice(&self.secret).map_err(|_| Rejected::Signature)?;
        mac.update(body);
        mac.verify_slice(&sig).map_err(|_| Rejected::Signature)?;

        // Only now is the body authentic enough to read its timestamp.
        let ts =
            serde_json::from_slice::<Value>(body).ok().and_then(|v| webhook_timestamp_ms(&v)).ok_or(Rejected::Stale)?;
        let ts = u64::try_from(ts).map_err(|_| Rejected::Stale)?;
        let sent = UNIX_EPOCH + Duration::from_millis(ts);
        let skew = match now.duration_since(sent) {
            Ok(d) => d,
            Err(e) => e.duration(),
        };
        if skew > MAX_SKEW {
            return Err(Rejected::Stale);
        }
        Ok(())
    }

    fn normalise(&self, headers: &http::HeaderMap, body: &[u8]) -> Result<Vec<CloudEvent>, Rejected> {
        let delivery = headers
            .get("linear-delivery")
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| malformed("missing Linear-Delivery header"))?;
        let v: Value = serde_json::from_slice(body).map_err(|_| malformed("body is not JSON"))?;
        let action = str_at(&v, &["action"]).ok_or_else(|| malformed("missing action"))?;
        let typ = str_at(&v, &["type"]).ok_or_else(|| malformed("missing type"))?;
        let id = str_at(&v, &["data", "id"]).ok_or_else(|| malformed("missing data.id"))?;
        let org = str_at(&v, &["organizationId"]).ok_or_else(|| malformed("missing organizationId"))?;

        let (object, action) = match (typ, action) {
            ("Issue", "create") => ("issue", "created"),
            ("Issue", "update") => ("issue", "updated"),
            ("Comment", "create") => ("comment", "created"),
            _ => return Ok(vec![]),
        };

        let time = event_time(&v).ok_or_else(|| malformed("no usable time"))?;
        let team = if object == "issue" {
            str_at(&v, &["data", "team", "id"]).or_else(|| str_at(&v, &["data", "teamId"]))
        } else {
            str_at(&v, &["data", "issue", "team", "id"])
                .or_else(|| str_at(&v, &["data", "issue", "teamId"]))
                .or_else(|| str_at(&v, &["data", "teamId"]))
        };
        let source = match team {
            Some(t) => format!("linear://org/{org}/team/{t}"),
            None => format!("linear://org/{org}"),
        };

        let mut e = CloudEvent::new("linear", delivery, source, object, action, time);
        e.data.url = str_at(&v, &["data", "url"]).or_else(|| str_at(&v, &["url"])).map(str::to_string);
        if object == "issue" {
            e.subject = str_at(&v, &["data", "identifier"]).map(str::to_string);
            e.data.ids.insert("issue".into(), id.to_string());
            e.data.title = str_at(&v, &["data", "title"]).map(clean_title);
        } else {
            e.subject = str_at(&v, &["data", "issue", "identifier"]).map(str::to_string);
            e.data.ids.insert("comment".into(), id.to_string());
            if let Some(i) = str_at(&v, &["data", "issueId"]).or_else(|| str_at(&v, &["data", "issue", "id"])) {
                e.data.ids.insert("issue".into(), i.to_string());
            }
            e.data.title = str_at(&v, &["data", "issue", "title"]).map(clean_title);
        }
        if let Some(t) = team {
            e.data.ids.insert("team".into(), t.to_string());
        }

        e.botabotactorkind = if str_at(&v, &["actor", "type"]) == Some("user") { "user" } else { "app" }.into();
        e.botabotactorid = str_at(&v, &["actor", "id"]).unwrap_or_default().to_string();
        e.botabotactorname = str_at(&v, &["actor", "name"]).map(clean_title).unwrap_or_default();

        e.validate().map_err(|_| malformed("event failed validation"))?;
        Ok(vec![e])
    }
}

/// `createdAt` if it is RFC 3339, else `webhookTimestamp` formatted as RFC 3339 UTC.
fn event_time(v: &Value) -> Option<String> {
    if let Some(c) = str_at(v, &["createdAt"]).filter(|c| OffsetDateTime::parse(c, &Rfc3339).is_ok()) {
        return Some(c.to_string());
    }
    let ms = webhook_timestamp_ms(v)?;
    let t = OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000).ok()?;
    t.format(&Rfc3339).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::{HeaderMap, HeaderName, HeaderValue};

    const ISSUE_CREATE: &[u8] = include_bytes!("../tests/fixtures/linear-issue-create.json");
    const ISSUE_UPDATE: &[u8] = include_bytes!("../tests/fixtures/linear-issue-update.json");
    const COMMENT_CREATE: &[u8] = include_bytes!("../tests/fixtures/linear-comment-create.json");
    const PROJECT_UPDATE: &[u8] = include_bytes!("../tests/fixtures/linear-project-update.json");
    const ORG: &str = "11111111-1111-4111-8111-111111111111";
    const TEAM: &str = "22222222-2222-4222-8222-222222222222";
    const ISSUE_ID: &str = "33333333-3333-4333-8333-333333333333";
    const TS_MS: u64 = 1_797_847_200_000;

    fn h(name: &'static str, value: &str) -> HeaderMap {
        let mut m = HeaderMap::new();
        m.insert(HeaderName::from_static(name), HeaderValue::from_str(value).unwrap());
        m
    }
    fn sign(body: &[u8]) -> String {
        let mut mac = HmacSha256::new_from_slice(b"s3cret").unwrap();
        mac.update(body);
        hex::encode(mac.finalize().into_bytes())
    }
    fn signed(body: &[u8]) -> HeaderMap {
        h("linear-signature", &sign(body))
    }
    fn at(offset_ms: i64) -> SystemTime {
        UNIX_EPOCH + Duration::from_millis((TS_MS as i64 + offset_ms) as u64)
    }
    fn linear() -> Linear {
        Linear::new(b"s3cret").unwrap()
    }
    fn delivery() -> HeaderMap {
        h("linear-delivery", "d-1")
    }

    #[test]
    fn good_signature_and_fresh_timestamp_pass() {
        assert_eq!(linear().verify(&signed(ISSUE_CREATE), ISSUE_CREATE, at(5_000)), Ok(()));
        assert_eq!(linear().verify(&signed(ISSUE_CREATE), ISSUE_CREATE, at(60_000)), Ok(()));
    }

    #[test]
    fn wrong_signature_is_rejected() {
        let bad = h("linear-signature", &"0".repeat(64));
        assert_eq!(linear().verify(&bad, ISSUE_CREATE, at(0)), Err(Rejected::Signature));
        // a signature for a different body
        assert_eq!(linear().verify(&signed(ISSUE_UPDATE), ISSUE_CREATE, at(0)), Err(Rejected::Signature));
        // a signature made with another secret
        let other = Linear::new(b"other").unwrap();
        assert_eq!(other.verify(&signed(ISSUE_CREATE), ISSUE_CREATE, at(0)), Err(Rejected::Signature));
    }

    #[test]
    fn bad_hex_and_truncated_signatures_are_rejected() {
        for s in ["zz", "abc", "", "  ", &sign(ISSUE_CREATE)[..32]] {
            assert_eq!(
                linear().verify(&h("linear-signature", s), ISSUE_CREATE, at(0)),
                Err(Rejected::Signature),
                "{s:?}"
            );
        }
    }

    #[test]
    fn missing_signature_is_rejected() {
        assert_eq!(linear().verify(&HeaderMap::new(), ISSUE_CREATE, at(0)), Err(Rejected::Signature));
    }

    #[test]
    fn stale_timestamp_is_rejected() {
        assert_eq!(linear().verify(&signed(ISSUE_CREATE), ISSUE_CREATE, at(61_000)), Err(Rejected::Stale));
        assert_eq!(linear().verify(&signed(ISSUE_CREATE), ISSUE_CREATE, at(-61_000)), Err(Rejected::Stale));
    }

    #[test]
    fn signed_body_without_timestamp_or_json_is_stale() {
        let no_ts: &[u8] = br#"{"action":"create"}"#;
        assert_eq!(linear().verify(&signed(no_ts), no_ts, at(0)), Err(Rejected::Stale));
        let junk: &[u8] = b"\xff\xfe not json";
        assert_eq!(linear().verify(&signed(junk), junk, at(0)), Err(Rejected::Stale));
    }

    #[test]
    fn signature_is_checked_before_freshness() {
        // unsigned and stale: the signature failure wins
        assert_eq!(linear().verify(&HeaderMap::new(), ISSUE_CREATE, at(3_600_000)), Err(Rejected::Signature));
    }

    #[test]
    fn empty_secret_cannot_be_built() {
        assert!(Linear::new(b"").is_err());
    }

    #[test]
    fn issue_create_normalises() {
        let e = &linear().normalise(&delivery(), ISSUE_CREATE).unwrap()[0];
        assert_eq!(e.id, "linear:d-1");
        assert_eq!(e.r#type, "dev.botabot.linear.issue.created");
        assert_eq!(e.source, format!("linear://org/{ORG}/team/{TEAM}"));
        assert_eq!(e.subject.as_deref(), Some("BOT-28"));
        assert_eq!(e.time, "2026-12-21T10:00:00.000Z");
        assert_eq!(e.data.ids["issue"], ISSUE_ID);
        assert_eq!(e.data.ids["team"], TEAM);
        assert_eq!(e.data.title.as_deref(), Some("Embers: event-driven agents"));
        assert_eq!(e.data.url.as_deref(), Some("https://linear.app/botabot/issue/BOT-28/embers"));
        assert_eq!(e.botabotactorkind, "user");
        assert_eq!(e.botabotactorname, "Sam Hamilton");
        assert!(e.validate().is_ok());
    }

    #[test]
    fn issue_update_and_comment_create_normalise() {
        let u = &linear().normalise(&delivery(), ISSUE_UPDATE).unwrap()[0];
        assert_eq!(u.r#type, "dev.botabot.linear.issue.updated");
        assert!(u.validate().is_ok());

        let c = &linear().normalise(&delivery(), COMMENT_CREATE).unwrap()[0];
        assert_eq!(c.r#type, "dev.botabot.linear.comment.created");
        assert_eq!(c.subject.as_deref(), Some("BOT-28"));
        assert_eq!(c.source, format!("linear://org/{ORG}/team/{TEAM}"));
        assert_eq!(c.data.ids["comment"], "66666666-6666-4666-8666-666666666666");
        assert_eq!(c.data.ids["issue"], ISSUE_ID);
        assert_eq!(c.data.title.as_deref(), Some("Embers: event-driven agents"));
        assert!(c.data.url.as_deref().unwrap().contains("#comment-abc"));
        assert!(c.validate().is_ok());
    }

    #[test]
    fn comment_without_identifier_or_team_has_no_subject_or_team() {
        let body = br#"{"action":"create","type":"Comment","createdAt":"2026-12-21T10:00:00.000Z","actor":{"id":"a","type":"user","name":"n"},"data":{"id":"c1","body":"x","issueId":"i1","issue":{"id":"i1","title":"t"}},"organizationId":"o1","webhookTimestamp":1797847200000}"#;
        let e = &linear().normalise(&delivery(), body).unwrap()[0];
        assert_eq!(e.subject, None);
        assert_eq!(e.source, "linear://org/o1");
        assert!(!e.data.ids.contains_key("team"));
        assert!(e.validate().is_ok());
    }

    #[test]
    fn non_user_actors_are_apps() {
        for t in ["OauthClient", "integration"] {
            let body = String::from_utf8(ISSUE_CREATE.to_vec())
                .unwrap()
                .replace(r#""type":"user""#, &format!(r#""type":"{t}""#));
            let e = &linear().normalise(&delivery(), body.as_bytes()).unwrap()[0];
            assert_eq!(e.botabotactorkind, "app");
        }
    }

    #[test]
    fn time_falls_back_to_webhook_timestamp() {
        let body = String::from_utf8(ISSUE_CREATE.to_vec()).unwrap().replace("2026-12-21T10:00:00.000Z", "not a time");
        let e = &linear().normalise(&delivery(), body.as_bytes()).unwrap()[0];
        assert_eq!(e.time, "2026-12-21T10:00:00Z");
        assert!(e.validate().is_ok());
    }

    #[test]
    fn other_resources_and_removes_give_nothing() {
        assert_eq!(linear().normalise(&delivery(), PROJECT_UPDATE), Ok(vec![]));
        let remove =
            String::from_utf8(ISSUE_CREATE.to_vec()).unwrap().replace(r#""action":"create""#, r#""action":"remove""#);
        assert_eq!(linear().normalise(&delivery(), remove.as_bytes()), Ok(vec![]));
        let comment_update =
            String::from_utf8(COMMENT_CREATE.to_vec()).unwrap().replace(r#""action":"create""#, r#""action":"update""#);
        assert_eq!(linear().normalise(&delivery(), comment_update.as_bytes()), Ok(vec![]));
    }

    #[test]
    fn malformed_deliveries_are_rejected_without_payload_text() {
        let l = linear();
        assert!(matches!(l.normalise(&HeaderMap::new(), ISSUE_CREATE), Err(Rejected::Malformed(_))));
        let bad: &[&[u8]] = &[
            b"not json SECRET",
            b"\xff\xfe",
            b"[]",
            br#"{"type":"Issue","data":{"id":"x"},"organizationId":"o"}"#,
            br#"{"action":"create","data":{"id":"x"},"organizationId":"o"}"#,
            br#"{"action":"create","type":"Issue","data":{},"organizationId":"o"}"#,
            br#"{"action":"create","type":"Issue","data":{"id":"x"}}"#,
            br#"{"action":"create","type":"Issue","data":{"id":"x"},"organizationId":"o"}"#,
        ];
        for b in bad {
            match l.normalise(&delivery(), b) {
                Err(Rejected::Malformed(r)) => assert!(!r.contains("SECRET")),
                other => panic!("expected Malformed for {:?}, got {other:?}", String::from_utf8_lossy(b)),
            }
        }
        // a delivery id that cannot be an event id
        assert!(matches!(l.normalise(&h("linear-delivery", "a b"), ISSUE_CREATE), Err(Rejected::Malformed(_))));
    }

    #[test]
    fn data_never_holds_the_body() {
        for body in [ISSUE_CREATE, COMMENT_CREATE] {
            let e = &linear().normalise(&delivery(), body).unwrap()[0];
            let json = serde_json::to_string(e).unwrap();
            assert!(!json.contains("SECRET-DESCRIPTION-TEXT"));
            assert!(!json.contains("SECRET-COMMENT-BODY"));
        }
    }
}
