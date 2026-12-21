//! GitHub webhooks: signature check and mapping to CloudEvents.

use std::time::SystemTime;

use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::Sha256;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::source::{EventSource, Rejected};
use crate::{CloudEvent, clean_title};

type HmacSha256 = Hmac<Sha256>;

/// A GitHub webhook source, keyed by the webhook's secret.
pub struct GitHub {
    secret: Vec<u8>,
}

impl GitHub {
    /// An empty secret is refused: it would make every signature forgeable.
    pub fn new(secret: &[u8]) -> Result<GitHub, Rejected> {
        if secret.is_empty() {
            return Err(Rejected::Signature);
        }
        Ok(GitHub { secret: secret.to_vec() })
    }
}

fn malformed(reason: &str) -> Rejected {
    Rejected::Malformed(reason.to_string())
}

fn header<'a>(headers: &'a http::HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok()).filter(|s| !s.is_empty())
}

fn str_at<'a>(v: &'a Value, path: &[&str]) -> Option<&'a str> {
    let mut cur = v;
    for key in path {
        cur = cur.get(key)?;
    }
    cur.as_str().filter(|s| !s.is_empty())
}

fn num_at(v: &Value, path: &[&str]) -> Option<u64> {
    let mut cur = v;
    for key in path {
        cur = cur.get(key)?;
    }
    cur.as_u64()
}

/// A string at `path` that is a valid RFC 3339 timestamp.
fn time_at<'a>(v: &'a Value, path: &[&str]) -> Option<&'a str> {
    str_at(v, path).filter(|t| OffsetDateTime::parse(t, &Rfc3339).is_ok())
}

/// `repository.pushed_at`: an integer (epoch seconds) or an RFC 3339 string, as RFC 3339 text.
fn pushed_at(v: &Value) -> Option<String> {
    let p = v.get("repository")?.get("pushed_at")?;
    if let Some(secs) = p.as_i64() {
        if secs < 0 {
            return None;
        }
        let t = OffsetDateTime::from_unix_timestamp(secs).ok()?;
        return t.format(&Rfc3339).ok();
    }
    time_at(v, &["repository", "pushed_at"]).map(str::to_string)
}

impl EventSource for GitHub {
    fn kind(&self) -> &'static str {
        "github"
    }

    /// GitHub sends no timestamp, so there is no freshness check; replays are caught by dedupe.
    fn verify(&self, headers: &http::HeaderMap, body: &[u8], _now: SystemTime) -> Result<(), Rejected> {
        let sig = header(headers, "x-hub-signature-256")
            .and_then(|s| s.trim().strip_prefix("sha256="))
            .and_then(|s| hex::decode(s).ok())
            .ok_or(Rejected::Signature)?;
        let mut mac = HmacSha256::new_from_slice(&self.secret).map_err(|_| Rejected::Signature)?;
        mac.update(body);
        mac.verify_slice(&sig).map_err(|_| Rejected::Signature)
    }

    fn normalise(&self, headers: &http::HeaderMap, body: &[u8]) -> Result<Vec<CloudEvent>, Rejected> {
        let delivery =
            header(headers, "x-github-delivery").ok_or_else(|| malformed("missing X-GitHub-Delivery header"))?;
        let event = header(headers, "x-github-event").ok_or_else(|| malformed("missing X-GitHub-Event header"))?;
        let v: Value = serde_json::from_slice(body).map_err(|_| malformed("body is not JSON"))?;
        if !v.is_object() {
            return Err(malformed("body is not an object"));
        }

        let action = str_at(&v, &["action"]);
        let (object, action) = match (event, action) {
            ("issues", Some("opened")) => ("issues", "opened"),
            ("pull_request", Some("opened")) => ("pull_request", "opened"),
            ("pull_request", Some("closed")) => ("pull_request", "closed"),
            ("push", _) => ("push", "pushed"),
            _ => return Ok(vec![]),
        };

        let repo = str_at(&v, &["repository", "full_name"])
            .filter(|r| r.split_once('/').is_some_and(|(o, n)| !o.is_empty() && !n.is_empty() && !n.contains('/')))
            .ok_or_else(|| malformed("missing repository.full_name"))?;

        let mut ids = vec![("repo", repo.to_string())];
        let (time, subject, url, title) = match object {
            "issues" => {
                let n = num_at(&v, &["issue", "number"]).ok_or_else(|| malformed("missing issue.number"))?;
                let time = time_at(&v, &["issue", "created_at"]).ok_or_else(|| malformed("no usable time"))?;
                ids.push(("number", n.to_string()));
                let url = str_at(&v, &["issue", "html_url"]);
                (time.to_string(), format!("issues/{n}"), url, str_at(&v, &["issue", "title"]).map(clean_title))
            }
            "pull_request" => {
                let n = num_at(&v, &["pull_request", "number"])
                    .or_else(|| num_at(&v, &["number"]))
                    .ok_or_else(|| malformed("missing pull_request.number"))?;
                let time = if action == "closed" {
                    time_at(&v, &["pull_request", "closed_at"]).or_else(|| time_at(&v, &["pull_request", "updated_at"]))
                } else {
                    time_at(&v, &["pull_request", "created_at"])
                }
                .ok_or_else(|| malformed("no usable time"))?;
                ids.push(("number", n.to_string()));
                if action == "closed" {
                    let merged = v.get("pull_request").and_then(|p| p.get("merged")).and_then(Value::as_bool);
                    ids.push(("merged", merged.ok_or_else(|| malformed("missing pull_request.merged"))?.to_string()));
                }
                let url = str_at(&v, &["pull_request", "html_url"]);
                (time.to_string(), format!("pull/{n}"), url, str_at(&v, &["pull_request", "title"]).map(clean_title))
            }
            _ => {
                let git_ref = str_at(&v, &["ref"]).ok_or_else(|| malformed("missing ref"))?;
                let after = str_at(&v, &["after"]).ok_or_else(|| malformed("missing after"))?;
                let time = time_at(&v, &["head_commit", "timestamp"])
                    .map(str::to_string)
                    .or_else(|| pushed_at(&v))
                    .ok_or_else(|| malformed("no usable time"))?;
                ids.push(("after", after.to_string()));
                let title = str_at(&v, &["head_commit", "message"])
                    .and_then(|m| m.lines().next())
                    .map(clean_title)
                    .filter(|t| !t.is_empty());
                (time, git_ref.to_string(), str_at(&v, &["compare"]), title)
            }
        };

        let mut e = CloudEvent::new("github", delivery, format!("github://repo/{repo}"), object, action, time);
        e.subject = Some(subject);
        e.data.url = url.map(str::to_string);
        e.data.title = title;
        for (k, val) in ids {
            e.data.ids.insert(k.into(), val);
        }

        e.botabotactorkind = if str_at(&v, &["sender", "type"]) == Some("User") { "user" } else { "app" }.into();
        e.botabotactorid = num_at(&v, &["sender", "id"]).map(|n| n.to_string()).unwrap_or_default();
        e.botabotactorname = str_at(&v, &["sender", "login"]).map(clean_title).unwrap_or_default();

        e.validate().map_err(|_| malformed("event failed validation"))?;
        Ok(vec![e])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::{HeaderMap, HeaderName, HeaderValue};
    use std::time::SystemTime;

    const ISSUES: &[u8] = include_bytes!("../tests/fixtures/github-issues-opened.json");
    const PR_OPENED: &[u8] = include_bytes!("../tests/fixtures/github-pull_request-opened.json");
    const PR_CLOSED: &[u8] = include_bytes!("../tests/fixtures/github-pull_request-closed.json");
    const PUSH: &[u8] = include_bytes!("../tests/fixtures/github-push.json");
    const PING: &[u8] = include_bytes!("../tests/fixtures/github-ping.json");
    const STAR: &[u8] = include_bytes!("../tests/fixtures/github-star.json");

    fn set(m: &mut HeaderMap, name: &'static str, value: &str) {
        m.insert(HeaderName::from_static(name), HeaderValue::from_str(value).unwrap());
    }
    fn sign(body: &[u8]) -> String {
        let mut mac = HmacSha256::new_from_slice(b"s3cret").unwrap();
        mac.update(body);
        hex::encode(mac.finalize().into_bytes())
    }
    fn signed(body: &[u8]) -> HeaderMap {
        let mut m = HeaderMap::new();
        set(&mut m, "x-hub-signature-256", &format!("sha256={}", sign(body)));
        m
    }
    fn with_sig(value: &str) -> HeaderMap {
        let mut m = HeaderMap::new();
        set(&mut m, "x-hub-signature-256", value);
        m
    }
    fn github() -> GitHub {
        GitHub::new(b"s3cret").unwrap()
    }
    fn hdrs(event: &str) -> HeaderMap {
        let mut m = HeaderMap::new();
        set(&mut m, "x-github-event", event);
        set(&mut m, "x-github-delivery", "0b0e2a50-0001");
        m
    }
    fn one(event: &str, body: &[u8]) -> CloudEvent {
        let mut v = github().normalise(&hdrs(event), body).unwrap();
        assert_eq!(v.len(), 1);
        let e = v.remove(0);
        assert!(e.validate().is_ok());
        e
    }
    fn replace(body: &[u8], from: &str, to: &str) -> Vec<u8> {
        let s = String::from_utf8(body.to_vec()).unwrap();
        assert!(s.contains(from), "{from}");
        s.replace(from, to).into_bytes()
    }

    #[test]
    fn good_signature_passes() {
        assert_eq!(github().verify(&signed(ISSUES), ISSUES, SystemTime::now()), Ok(()));
    }

    #[test]
    fn wrong_missing_or_unprefixed_signatures_are_rejected() {
        let now = SystemTime::now();
        let g = github();
        assert_eq!(g.verify(&HeaderMap::new(), ISSUES, now), Err(Rejected::Signature));
        assert_eq!(g.verify(&with_sig(&format!("sha256={}", "0".repeat(64))), ISSUES, now), Err(Rejected::Signature));
        assert_eq!(g.verify(&signed(PUSH), ISSUES, now), Err(Rejected::Signature));
        // no sha256= prefix
        assert_eq!(g.verify(&with_sig(&sign(ISSUES)), ISSUES, now), Err(Rejected::Signature));
        // sha1 style prefix
        assert_eq!(g.verify(&with_sig(&format!("sha1={}", sign(ISSUES))), ISSUES, now), Err(Rejected::Signature));
        // another secret
        let other = GitHub::new(b"other").unwrap();
        assert_eq!(other.verify(&signed(ISSUES), ISSUES, now), Err(Rejected::Signature));
        for bad in ["sha256=zz", "sha256=abc", "sha256=", "", "sha256"] {
            assert_eq!(g.verify(&with_sig(bad), ISSUES, now), Err(Rejected::Signature), "{bad:?}");
        }
        let short = format!("sha256={}", &sign(ISSUES)[..32]);
        assert_eq!(g.verify(&with_sig(&short), ISSUES, now), Err(Rejected::Signature));
    }

    #[test]
    fn empty_secret_cannot_be_built() {
        assert!(GitHub::new(b"").is_err());
    }

    #[test]
    fn issues_opened_normalises() {
        let e = one("issues", ISSUES);
        assert_eq!(e.id, "github:0b0e2a50-0001");
        assert_eq!(e.r#type, "dev.botabot.github.issues.opened");
        assert_eq!(e.source, "github://repo/elevatdTraining/botabot");
        assert_eq!(e.subject.as_deref(), Some("issues/42"));
        assert_eq!(e.time, "2026-12-21T10:00:00Z");
        assert_eq!(e.data.ids["repo"], "elevatdTraining/botabot");
        assert_eq!(e.data.ids["number"], "42");
        assert_eq!(e.data.url.as_deref(), Some("https://github.com/elevatdTraining/botabot/issues/42"));
        assert_eq!(e.data.title.as_deref(), Some("Wire the broker up"));
        assert_eq!(e.botabotactorkind, "user");
        assert_eq!(e.botabotactorid, "9");
        assert_eq!(e.botabotactorname, "samilton");
    }

    #[test]
    fn pull_request_opened_and_closed_normalise() {
        let o = one("pull_request", PR_OPENED);
        assert_eq!(o.r#type, "dev.botabot.github.pull_request.opened");
        assert_eq!(o.subject.as_deref(), Some("pull/7"));
        assert_eq!(o.time, "2026-12-21T11:00:00Z");
        assert_eq!(o.data.ids["number"], "7");
        assert!(!o.data.ids.contains_key("merged"));
        assert_eq!(o.data.title.as_deref(), Some("Add GitHub source"));
        assert_eq!(o.data.url.as_deref(), Some("https://github.com/elevatdTraining/botabot/pull/7"));

        let c = one("pull_request", PR_CLOSED);
        assert_eq!(c.r#type, "dev.botabot.github.pull_request.closed");
        assert_eq!(c.time, "2026-12-21T12:00:00Z");
        assert_eq!(c.data.ids["merged"], "true");

        let unmerged = replace(PR_CLOSED, r#""merged":true"#, r#""merged":false"#);
        assert_eq!(one("pull_request", &unmerged).data.ids["merged"], "false");

        // closed_at missing: fall back to updated_at
        let no_closed = replace(PR_CLOSED, r#""closed_at":"2026-12-21T12:00:00Z""#, r#""closed_at":null"#);
        assert_eq!(one("pull_request", &no_closed).time, "2026-12-21T12:30:00Z");
    }

    #[test]
    fn push_normalises() {
        let e = one("push", PUSH);
        assert_eq!(e.r#type, "dev.botabot.github.push.pushed");
        assert_eq!(e.subject.as_deref(), Some("refs/heads/main"));
        assert_eq!(e.time, "2026-12-21T10:00:00-06:00");
        assert_eq!(e.data.ids["repo"], "elevatdTraining/botabot");
        assert_eq!(e.data.ids["after"], "2222222222222222222222222222222222222222");
        assert_eq!(
            e.data.url.as_deref(),
            Some("https://github.com/elevatdTraining/botabot/compare/111111111111...222222222222")
        );
        assert_eq!(e.data.title.as_deref(), Some("Add the GitHub source"));
    }

    #[test]
    fn push_branch_delete_has_no_title_and_needs_pushed_at() {
        let del = replace(
            PUSH,
            r#""head_commit":{"id":"2222222222222222222222222222222222222222","message":"Add the GitHub source\n\nSECRET-COMMIT-BODY","timestamp":"2026-12-21T10:00:00-06:00","url":"https://github.com/elevatdTraining/botabot/commit/2222222"}"#,
            r#""head_commit":null"#,
        );
        // no time anywhere
        assert!(matches!(github().normalise(&hdrs("push"), &del), Err(Rejected::Malformed(_))));
        let int = replace(&del, r#""repository":{"#, r#""repository":{"pushed_at":1797847200,"#);
        let e = one("push", &int);
        assert_eq!(e.r#type, "dev.botabot.github.push.pushed");
        assert_eq!(e.time, "2026-12-21T10:00:00Z");
        // an RFC 3339 string works too
        let text = replace(&del, r#""repository":{"#, r#""repository":{"pushed_at":"2026-12-21T09:00:00Z","#);
        assert_eq!(one("push", &text).time, "2026-12-21T09:00:00Z");
        // unusable values are Malformed, never a panic
        for bad in ["9223372036854775807", "-9223372036854775808", "1e400", "-1", "true", r#""soon""#] {
            let b = replace(&del, r#""repository":{"#, &format!(r#""repository":{{"pushed_at":{bad},"#));
            assert!(matches!(github().normalise(&hdrs("push"), &b), Err(Rejected::Malformed(_))), "{bad}");
        }
        assert_eq!(e.data.title, None);
    }

    #[test]
    fn bots_are_apps() {
        for t in ["Bot", "Organization"] {
            let body = replace(ISSUES, r#""type":"User""#, &format!(r#""type":"{t}""#));
            assert_eq!(one("issues", &body).botabotactorkind, "app");
        }
    }

    #[test]
    fn unhandled_events_and_actions_give_nothing() {
        let g = github();
        assert_eq!(g.normalise(&hdrs("ping"), PING), Ok(vec![]));
        assert_eq!(g.normalise(&hdrs("star"), STAR), Ok(vec![]));
        let edited = replace(ISSUES, r#""action":"opened""#, r#""action":"edited""#);
        assert_eq!(g.normalise(&hdrs("issues"), &edited), Ok(vec![]));
        let sync = replace(PR_OPENED, r#""action":"opened""#, r#""action":"synchronize""#);
        assert_eq!(g.normalise(&hdrs("pull_request"), &sync), Ok(vec![]));
    }

    #[test]
    fn malformed_deliveries_are_rejected_without_payload_text() {
        let g = github();
        let mut no_event = HeaderMap::new();
        set(&mut no_event, "x-github-delivery", "d");
        let mut no_delivery = HeaderMap::new();
        set(&mut no_delivery, "x-github-event", "issues");
        assert!(matches!(g.normalise(&no_event, ISSUES), Err(Rejected::Malformed(_))));
        assert!(matches!(g.normalise(&no_delivery, ISSUES), Err(Rejected::Malformed(_))));
        let mut bad_id = hdrs("issues");
        set(&mut bad_id, "x-github-delivery", "a b");
        assert!(matches!(g.normalise(&bad_id, ISSUES), Err(Rejected::Malformed(_))));

        let cases: &[(&str, &[u8])] = &[
            ("issues", b"not json SECRET"),
            ("issues", b"\xff\xfe"),
            ("issues", b"[]"),
            ("ping", b"not json SECRET"),
            ("issues", br#"{"action":"opened","repository":{"full_name":"o/r"}}"#),
            ("issues", br#"{"action":"opened","issue":{"number":1,"title":"t","created_at":"2026-12-21T10:00:00Z"}}"#),
            ("issues", br#"{"action":"opened","issue":{"number":1,"title":"t","created_at":"nope"},"repository":{"full_name":"o/r"}}"#),
            ("issues", br#"{"action":"opened","issue":{"title":"t","created_at":"2026-12-21T10:00:00Z"},"repository":{"full_name":"o/r"}}"#),
            ("issues", br#"{"action":"opened","issue":{"number":1,"title":"t","created_at":"2026-12-21T10:00:00Z"},"repository":{"full_name":"nope"}}"#),
            ("pull_request", br#"{"action":"closed","number":1,"pull_request":{"title":"t"},"repository":{"full_name":"o/r"}}"#),
            ("push", br#"{"after":"abc","repository":{"full_name":"o/r"}}"#),
        ];
        for (ev, b) in cases {
            match g.normalise(&hdrs(ev), b) {
                Err(Rejected::Malformed(r)) => assert!(!r.contains("SECRET")),
                other => panic!("expected Malformed for {ev} {:?}, got {other:?}", String::from_utf8_lossy(b)),
            }
        }
    }

    #[test]
    fn data_never_holds_a_body() {
        for (ev, body) in [("issues", ISSUES), ("pull_request", PR_OPENED), ("pull_request", PR_CLOSED), ("push", PUSH)]
        {
            let json = serde_json::to_string(&one(ev, body)).unwrap();
            assert!(!json.contains("SECRET-"), "{ev}");
        }
    }
}
